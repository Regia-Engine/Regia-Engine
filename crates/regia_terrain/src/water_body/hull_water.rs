// SPDX-License-Identifier: MIT
// Portions ported from Swash (https://github.com/Zicore/swash, commit 339d120f44c268ef43c3d9b30b94b7cc63fcadc8),
// src/physics/waterForces.ts. Copyright (c) 2026 Zicore; MIT licence
// (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Hull water forces (ADR-16500): buoyancy from the submerged volume of a body's own convex
//! hulls, plus per-face pressure drag, skin drag and wave-slope lift.
//!
//! This sits beside [`super::float`]: sphere floaters and [`super::float::float_forces`] are
//! unchanged. There is no float flag. A hull floats or sinks because its mass displaces less or
//! more than its weight in water. The deterministic step [`hull_float_step`] is pure `f32` with
//! `libm` square roots and a fixed operation order. Added mass, slam, the log-law bed current and
//! air drag are not part of this step. The sample velocity is used at full strength (the near-bed
//! factor is 1). A body uses either a [`super::float::Floater`] or a [`HullFloater`], not both:
//! the physics bridge keeps the sphere result when both are present.
//!
//! Vertices are in the rigid-body frame. The center of mass is in that same frame. Torques are
//! about the center of mass. The relative velocity at a point uses the arm from the center of
//! mass, `ω × (point − com)`, because the linear velocity is the center-of-mass velocity.

use regia_app::prelude::*;
use serde::{Deserialize, Serialize};

use super::GRAVITY;
use super::float::{FRESH_WATER_DENSITY, SEA_WATER_DENSITY};

/// Most hulls one force evaluation reads. Bodies past this are ignored.
pub const MAX_HULLS: usize = 512;

/// Most vertices one [`HullMesh`] stores.
pub const MAX_HULL_VERTS: usize = 256;

/// Most triangles one [`HullMesh`] stores.
pub const MAX_HULL_TRIS: usize = 512;

/// Pressure coefficient on a face looking into the relative current.
pub const PRESSURE_FRONT: f32 = 1.1;

/// Pressure coefficient on a face looking away from the relative current.
pub const PRESSURE_BACK: f32 = 0.35;

/// Skin-friction coefficient in `0.5 * ρ * HULL_SKIN * area * speed`.
pub const HULL_SKIN: f32 = 0.02;

/// Lateral lift scale: the horizontal force is `-SLOPE_LIFT * slope * (ρ g V)`.
pub const SLOPE_LIFT: f32 = 1.5;

/// Surface-bobbing damper ratio. Quadratic drag is weak at settle speed; this linear
/// term is `2 * SURFACE_DAMPER * sqrt(spring * mass)` on the vertical relative velocity.
pub const SURFACE_DAMPER: f32 = 0.22;

/// Submerged share `4 f (1 − f)` below this skips the surface damper.
pub const DAMPER_EDGE_MIN: f32 = 0.001;

/// Canonical NaN bits for a square root that is not a number (`0x7fc0_0000`).
const CANONICAL_NAN_BITS: u32 = 0x7fc0_0000;

/// Closed volume below this (m³) is treated as flat.
const FLAT_VOLUME: f32 = 1.0e-12;

/// Why [`HullMesh::from_triangles`] refused a mesh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HullMeshError {
    /// No vertices or no triangles.
    Empty,
    /// A coordinate was not finite.
    NotFinite,
    /// An index did not name a vertex.
    Index,
    /// The closed volume is below `1e-12` m³ in absolute value.
    Flat,
    /// More than [`MAX_HULL_VERTS`] vertices or [`MAX_HULL_TRIS`] triangles.
    TooBig,
}

impl std::fmt::Display for HullMeshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "hull mesh is empty"),
            Self::NotFinite => write!(f, "hull mesh has a non-finite coordinate"),
            Self::Index => write!(f, "hull mesh index is out of range"),
            Self::Flat => write!(f, "hull mesh closed volume is below 1e-12 m3"),
            Self::TooBig => write!(f, "hull mesh exceeds the vertex or triangle cap"),
        }
    }
}

impl std::error::Error for HullMeshError {}

/// One convex hull in the rigid-body frame: outward triangles and a positive closed volume.
///
/// [`HullMesh::from_triangles`] flips every triangle when the signed volume is negative, so the
/// stored winding is outward (right-handed) and `volume` is positive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HullMesh {
    vertices: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    normals: Vec<[f32; 3]>,
    volume: f32,
    /// Farthest vertex from the body origin (m). The dry test compares the plane distance to this.
    radius: f32,
}

impl HullMesh {
    /// Local vertices in the order referenced by [`Self::triangles`].
    #[must_use]
    pub fn vertices(&self) -> &[[f32; 3]] {
        &self.vertices
    }

    /// Outward triangle indices after winding correction.
    #[must_use]
    pub fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }

    /// Builds a hull from body-frame vertices and triangle indices.
    ///
    /// `indices` is a flat list, three per triangle. Indices past the last complete triangle are
    /// ignored. A negative closed volume swaps the second and third index of every triangle before
    /// the normals are stored.
    pub fn from_triangles(vertices: &[[f32; 3]], indices: &[u32]) -> Result<Self, HullMeshError> {
        if vertices.is_empty() || indices.len() < 3 {
            return Err(HullMeshError::Empty);
        }
        if vertices.len() > MAX_HULL_VERTS || indices.len() / 3 > MAX_HULL_TRIS {
            return Err(HullMeshError::TooBig);
        }
        if vertices.iter().flatten().any(|c| !c.is_finite()) {
            return Err(HullMeshError::NotFinite);
        }
        let (tris, _) = indices.as_chunks::<3>();
        if tris.is_empty() {
            return Err(HullMeshError::Empty);
        }
        let n = vertices.len() as u32;
        if tris.iter().any(|t| t[0] >= n || t[1] >= n || t[2] >= n) {
            return Err(HullMeshError::Index);
        }
        let mut triangles: Vec<[u32; 3]> = tris.to_vec();
        if signed_volume(vertices, &triangles) < 0.0 {
            for tri in &mut triangles {
                tri.swap(1, 2);
            }
        }
        let volume = signed_volume(vertices, &triangles);
        if !volume.is_finite() || volume < FLAT_VOLUME {
            return Err(HullMeshError::Flat);
        }
        let mut normals = Vec::with_capacity(triangles.len());
        for tri in &triangles {
            normals.push(face_normal(
                vertices[tri[0] as usize],
                vertices[tri[1] as usize],
                vertices[tri[2] as usize],
            ));
        }
        let radius = vertices
            .iter()
            .map(|v| det_sqrt(dot(*v, *v)))
            .fold(0.0_f32, f32::max);
        Ok(Self {
            vertices: vertices.to_vec(),
            triangles,
            normals,
            volume,
            radius,
        })
    }

    /// An axis-aligned box centered on the body origin, outward winding, volume `8 hx hy hz`.
    pub fn box_centered(half: [f32; 3]) -> Result<Self, HullMeshError> {
        let (hx, hy, hz) = (half[0], half[1], half[2]);
        if !(hx.is_finite() && hy.is_finite() && hz.is_finite()) || hx <= 0.0 || hy <= 0.0 || hz <= 0.0 {
            return Err(HullMeshError::Flat);
        }
        let v = [
            [-hx, -hy, -hz],
            [hx, -hy, -hz],
            [hx, hy, -hz],
            [-hx, hy, -hz],
            [-hx, -hy, hz],
            [hx, -hy, hz],
            [hx, hy, hz],
            [-hx, hy, hz],
        ];
        // -Z, +Z, -Y, +Y, -X, +X. Each face is two triangles, right-handed outward.
        let indices: [u32; 36] = [
            0, 3, 2, 0, 2, 1, // -Z
            4, 5, 6, 4, 6, 7, // +Z
            0, 1, 5, 0, 5, 4, // -Y
            3, 7, 6, 3, 6, 2, // +Y
            0, 4, 7, 0, 7, 3, // -X
            1, 2, 6, 1, 6, 5, // +X
        ];
        Self::from_triangles(&v, &indices)
    }

    /// Closed volume (m³), positive.
    #[must_use]
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// Vertex count.
    #[must_use]
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    /// Triangle count.
    #[must_use]
    pub fn triangle_count(&self) -> usize {
        self.triangles.len()
    }
}

/// Where the hull body is and how it moves.
///
/// `position` is the rigid-body origin. `linear_velocity` is the center of mass. `rotation` is
/// `[x, y, z, w]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HullPose {
    /// Body origin (m), world.
    pub position: [f32; 3],
    /// Unit quaternion `[x, y, z, w]`. A zero-length quaternion is read as the identity.
    pub rotation: [f32; 4],
    /// Center of mass in the body frame (m).
    pub center_of_mass: [f32; 3],
    /// Center-of-mass velocity (m/s), world.
    pub linear_velocity: [f32; 3],
    /// Angular velocity (rad/s), world.
    pub angular_velocity: [f32; 3],
}

impl Default for HullPose {
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
            center_of_mass: [0.0; 3],
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
        }
    }
}

/// The water plane at the body's horizontal position.
///
/// `height` is the surface height (m) at the body origin's `(x, z)`. `slope_x` and `slope_z`
/// are `∂h/∂x` and `∂h/∂z` (`gx`, `gz`). The unit normal is `normalize(-gx, 1, -gz)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HullWaterPlane {
    /// Surface height (m) at the body's `(x, z)`.
    pub height: f32,
    /// `∂h/∂x`.
    pub slope_x: f32,
    /// `∂h/∂z`.
    pub slope_z: f32,
    /// Water velocity (m/s), world. Used at full strength.
    pub velocity: [f32; 3],
}

impl HullWaterPlane {
    /// A level plane at `height` with no current.
    #[must_use]
    pub fn flat(height: f32) -> Self {
        Self {
            height,
            slope_x: 0.0,
            slope_z: 0.0,
            velocity: [0.0; 3],
        }
    }

    /// A plane from a sampled surface. `normal` is the unit surface normal.
    ///
    /// `slope_x = -nx / ny` and `slope_z = -nz / ny` when `ny` is at least `1e-4`. A normal
    /// that does not point up becomes a level plane at `height`.
    #[must_use]
    pub fn from_surface(height: f32, normal: [f32; 3], velocity: [f32; 3]) -> Self {
        let slope = if normal[1] >= 1.0e-4 {
            [-normal[0] / normal[1], -normal[2] / normal[1]]
        } else {
            [0.0, 0.0]
        };
        Self {
            height,
            slope_x: slope[0],
            slope_z: slope[1],
            velocity,
        }
    }
}

/// The water's push on one hull body, without the body's weight.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct HullWaterForces {
    /// Net force (N), world: buoyancy, slope lift, pressure, skin and the surface damper.
    pub force: [f32; 3],
    /// Net torque about the center of mass (N·m), world.
    pub torque: [f32; 3],
    /// Submerged volume (m³), summed over the hulls and clamped per hull to `[0, hull volume]`.
    pub submerged_volume: f32,
    /// Submerged share of the hulls' closed volume, `0..=1`.
    pub submerged_fraction: f32,
}

/// A dynamic body whose convex hulls displace water (ADR-16500).
///
/// `fluid_density` defaults to fresh water ([`FRESH_WATER_DENSITY`], 1000 kg/m³). Sea water is
/// [`SEA_WATER_DENSITY`] (1025), set by the scene. Mass is the rigid body's mass, not a flag on
/// this component.
#[derive(Component, Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HullFloater {
    /// Convex hulls in the rigid-body frame. At most [`MAX_HULLS`] are read.
    pub hulls: Vec<HullMesh>,
    /// Density of the water (kg/m³). Missing values deserialize as fresh water.
    #[serde(default = "fresh_fluid")]
    pub fluid_density: f32,
}

fn fresh_fluid() -> f32 {
    FRESH_WATER_DENSITY
}

impl HullFloater {
    /// Hulls in fresh water.
    #[must_use]
    pub fn new(hulls: Vec<HullMesh>) -> Self {
        Self {
            hulls,
            fluid_density: FRESH_WATER_DENSITY,
        }
    }
}

/// Last hull-water step written by the physics bridge. `None` on the entity before the first step.
#[derive(Component, Debug, Clone, Copy, PartialEq, Default, Serialize)]
pub struct HullFloaterState {
    /// Force (N), world.
    pub force: [f32; 3],
    /// Torque about the center of mass (N·m), world.
    pub torque: [f32; 3],
    /// Submerged volume (m³).
    pub submerged_volume: f32,
    /// Submerged share, `0..=1`.
    pub submerged_fraction: f32,
    /// Water clock tick of the step.
    pub tick: u64,
}

/// Pose after [`hull_float_step`]. `submerged_volume` is the volume displaced at the pose the
/// step started from (the volume whose force was integrated), not a second sample at the end pose.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HullFloatState {
    /// Body origin (m).
    pub position: [f32; 3],
    /// Quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// Center-of-mass velocity (m/s).
    pub linear_velocity: [f32; 3],
    /// Angular velocity (rad/s), world.
    pub angular_velocity: [f32; 3],
    /// Submerged volume at the incoming pose (m³).
    pub submerged_volume: f32,
}

impl HullFloatState {
    /// A resting pose at `position` with identity rotation.
    #[must_use]
    pub fn at(position: [f32; 3]) -> Self {
        Self {
            position,
            rotation: [0.0, 0.0, 0.0, 1.0],
            linear_velocity: [0.0; 3],
            angular_velocity: [0.0; 3],
            submerged_volume: 0.0,
        }
    }
}

/// Diagonal inverse inertia (1 / (kg·m²)) of a solid box about `com`, in the body frame.
///
/// About the geometric center, `Ixx = m (hy² + hz²) / 3` and cyclic. The shift to `com` adds
/// `m (cy² + cz²)` on `Ixx` and cyclic (parallel axis, diagonal terms only). A non-positive or
/// non-finite mass, or a non-positive half-extent, returns zeros so that axis does not accelerate.
#[must_use]
pub fn solid_box_inv_inertia(half: [f32; 3], mass: f32, com: [f32; 3]) -> [f32; 3] {
    if !(mass.is_finite() && mass > 0.0) {
        return [0.0; 3];
    }
    let (hx, hy, hz) = (half[0], half[1], half[2]);
    if !(hx.is_finite() && hy.is_finite() && hz.is_finite()) || hx <= 0.0 || hy <= 0.0 || hz <= 0.0 {
        return [0.0; 3];
    }
    let (cx, cy, cz) = (com[0], com[1], com[2]);
    let ixx = mass * (hy * hy + hz * hz) / 3.0 + mass * (cy * cy + cz * cz);
    let iyy = mass * (hx * hx + hz * hz) / 3.0 + mass * (cx * cx + cz * cz);
    let izz = mass * (hx * hx + hy * hy) / 3.0 + mass * (cx * cx + cy * cy);
    [inv_or_zero(ixx), inv_or_zero(iyy), inv_or_zero(izz)]
}

/// Buoyancy, per-face drag and slope lift on `hulls` at `pose`.
///
/// Summation order, which a replay must keep: hulls in slice order (at most [`MAX_HULLS`]),
/// triangles in stored order, then the clipped polygon's fan from its first corner. Each
/// triangle is clipped against the plane in body space. The submerged volume is the sum of
/// signed tetrahedra from an apex on the plane (`n * height`, so the lid adds nothing). A hull
/// whose signed sum is below `1e-12` m³ contributes nothing. A larger sum is clamped to that
/// hull's closed volume before the lift, and the centroid stays the tetrahedron centroid.
///
/// Per clipped sub-triangle the pressure is
/// `0.5 * ρ * area * un * |un| * (un < 0 ? PRESSURE_FRONT : PRESSURE_BACK)` along the outward
/// normal of the original triangle, plus skin `0.5 * ρ * HULL_SKIN * area * speed` along the
/// relative velocity. `un` is the relative velocity dotted with that normal. The relative
/// velocity is the water velocity minus the center-of-mass velocity minus `ω × (point − com)`,
/// all in body axes. The point is the average of the three clipped corners.
///
/// Lift is `(-SLOPE_LIFT * gx * G, G, -SLOPE_LIFT * gz * G)` with `G = ρ g V` at the submerged
/// centroid. Weight is not included. The surface damper, once per body, is
/// `edge = 4 f (1 − f)`, `spring = ρ g π r² edge`,
/// `damping = 2 * SURFACE_DAMPER * sqrt(spring * mass)`, added on world Y as `damping * uy`
/// when `edge > DAMPER_EDGE_MIN`. `r` is the farthest vertex from the center of mass. `f` is the
/// submerged share. `uy` is the water's vertical velocity minus the body's.
///
/// `gravity` is the downward acceleration (m/s²), used as `g` above. A non-finite plane, a
/// non-finite positive density, or a non-finite result returns zero forces. Square roots go
/// through [`det_sqrt`].
#[must_use]
pub fn hull_water_forces(
    hulls: &[HullMesh],
    pose: &HullPose,
    plane: &HullWaterPlane,
    fluid_density: f32,
    mass: f32,
    gravity: f32,
) -> HullWaterForces {
    let _span = tracing::debug_span!("hull_water_forces", hulls = hulls.len().min(MAX_HULLS)).entered();
    let zero = HullWaterForces::default();
    if !(fluid_density.is_finite() && fluid_density > 0.0 && gravity.is_finite() && gravity >= 0.0) {
        return zero;
    }
    if !plane.height.is_finite()
        || !plane.slope_x.is_finite()
        || !plane.slope_z.is_finite()
        || plane.velocity.iter().any(|c| !c.is_finite())
    {
        return zero;
    }
    let rows = quat_rows(pose.rotation);
    let gx = plane.slope_x;
    let gz = plane.slope_z;
    let gn = 1.0 / det_sqrt(1.0 + gx * gx + gz * gz);
    if !gn.is_finite() {
        return zero;
    }
    let n_world = [-gx * gn, gn, -gz * gn];
    let n_body = mul_t(&rows, n_world);
    let height = (plane.height - pose.position[1]) * gn;
    let flow_body = mul_t(&rows, plane.velocity);
    let vel_body = mul_t(&rows, pose.linear_velocity);
    let ang_body = mul_t(&rows, pose.angular_velocity);
    let com = pose.center_of_mass;
    let mut total_volume = 0.0_f32;
    let mut closed = 0.0_f32;
    let mut force_body = [0.0_f32; 3];
    let mut torque_body = [0.0_f32; 3];
    let mut lift = [0.0_f32; 3];
    let mut lift_torque = [0.0_f32; 3];
    let mut mean_radius = 0.0_f32;
    for hull in hulls.iter().take(MAX_HULLS) {
        closed += hull.volume;
        mean_radius = mean_radius.max(hull_span_radius(hull, com));
        if height < -hull.radius {
            continue;
        }
        let (volume, centroid, drag, drag_torque) = hull_clip(
            hull,
            n_body,
            height,
            &ClipFrame {
                flow: flow_body,
                vel: vel_body,
                ang: ang_body,
                com,
            },
            fluid_density,
        );
        if volume <= FLAT_VOLUME {
            continue;
        }
        let clamped = volume.min(hull.volume);
        total_volume += clamped;
        force_body = add(force_body, drag);
        torque_body = add(torque_body, drag_torque);
        let g_buoy = fluid_density * gravity * clamped;
        let lift_h = [-SLOPE_LIFT * gx * g_buoy, g_buoy, -SLOPE_LIFT * gz * g_buoy];
        let arm = mul(&rows, sub(centroid, com));
        lift = add(lift, lift_h);
        lift_torque = add(lift_torque, cross(arm, lift_h));
    }
    if total_volume <= FLAT_VOLUME || closed <= FLAT_VOLUME {
        return zero;
    }
    let mut force = add(mul(&rows, force_body), lift);
    let torque = add(mul(&rows, torque_body), lift_torque);
    let part = (total_volume / closed).clamp(0.0, 1.0);
    let edge = 4.0 * part * (1.0 - part);
    if edge > DAMPER_EDGE_MIN && mass.is_finite() && mass > 0.0 && mean_radius > 0.0 {
        let spring = fluid_density * gravity * std::f32::consts::PI * mean_radius * mean_radius * edge;
        let damping = 2.0 * SURFACE_DAMPER * det_sqrt(spring * mass);
        let uy = plane.velocity[1] - pose.linear_velocity[1];
        if damping.is_finite() && uy.is_finite() {
            force[1] += damping * uy;
        }
    }
    if !force.iter().all(|c| c.is_finite()) || !torque.iter().all(|c| c.is_finite()) {
        return zero;
    }
    HullWaterForces {
        force,
        torque,
        submerged_volume: total_volume,
        submerged_fraction: part,
    }
}

/// Mass, inertia and fluid for [`hull_float_step`].
///
/// `center_of_mass` is in the body frame. `inv_inertia` is the diagonal inverse inertia about
/// that center, also in the body frame. A non-finite or zero component adds no angular
/// acceleration on that axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HullFloatBody {
    /// Fluid density (kg/m³).
    pub fluid_density: f32,
    /// Mass (kg).
    pub mass: f32,
    /// Diagonal inverse inertia (1/(kg·m²)), body frame.
    pub inv_inertia: [f32; 3],
    /// Center of mass in the body frame (m).
    pub center_of_mass: [f32; 3],
    /// Gravity magnitude (m/s²). The step adds `(0, -gravity, 0)`.
    pub gravity: f32,
}

/// One deterministic step. See [`hull_float_step`] for the operation order.
///
/// `steps` integrations. `submerged_volume` on the result is from the last integrated pose.
#[must_use]
pub fn hull_float_steps(
    hulls: &[HullMesh],
    mut state: HullFloatState,
    plane: &HullWaterPlane,
    body: &HullFloatBody,
    dt: f32,
    steps: u32,
) -> HullFloatState {
    for _ in 0..steps {
        state = hull_float_step(hulls, state, plane, body, dt);
    }
    state
}

/// One semi-implicit step. The water force does not include weight; this step adds it.
///
/// Operation order, all `f32`:
/// 1. [`hull_water_forces`] at the incoming pose.
/// 2. If `mass` is not finite or not positive, or `dt` is not finite or not positive, return the
///    incoming pose with that step's submerged volume and do not move.
/// 3. `a = force / mass + (0, -gravity, 0)`. `v = v + a * dt`.
/// 4. `torque_body = Rᵀ * torque`. `alpha_body_i = torque_body_i * inv_inertia_i` (a non-finite
///    or zero inverse inertia adds nothing on that axis). `alpha = R * alpha_body`.
///    `ω = ω + alpha * dt`.
/// 5. `dq = 0.5 * dt * (ω ⊗ q)` with the Hamilton product of pure `ω` and `q` (`[x, y, z, w]`).
///    `q' = normalize(q + dq)`. A zero-length quaternion is the identity `(0, 0, 0, 1)`.
/// 6. The stored position is the body origin. The center of mass moves by `v * dt`:
///    `r = R * com`, `r' = R' * com`, `origin' = origin + r + v * dt − r'`.
#[must_use]
pub fn hull_float_step(
    hulls: &[HullMesh],
    state: HullFloatState,
    plane: &HullWaterPlane,
    body: &HullFloatBody,
    dt: f32,
) -> HullFloatState {
    let HullFloatBody {
        fluid_density,
        mass,
        inv_inertia,
        center_of_mass,
        gravity,
    } = *body;
    let pose = HullPose {
        position: state.position,
        rotation: state.rotation,
        center_of_mass,
        linear_velocity: state.linear_velocity,
        angular_velocity: state.angular_velocity,
    };
    let forces = hull_water_forces(hulls, &pose, plane, fluid_density, mass, gravity);
    if !(mass.is_finite() && mass > 0.0 && dt.is_finite() && dt > 0.0 && gravity.is_finite()) {
        return HullFloatState {
            submerged_volume: forces.submerged_volume,
            ..state
        };
    }
    let inv_mass = 1.0 / mass;
    let linear = [
        state.linear_velocity[0] + forces.force[0] * inv_mass * dt,
        state.linear_velocity[1] + (forces.force[1] * inv_mass - gravity) * dt,
        state.linear_velocity[2] + forces.force[2] * inv_mass * dt,
    ];
    let rows = quat_rows(state.rotation);
    let torque_body = mul_t(&rows, forces.torque);
    let alpha_body = [
        torque_body[0] * finite_or_zero(inv_inertia[0]),
        torque_body[1] * finite_or_zero(inv_inertia[1]),
        torque_body[2] * finite_or_zero(inv_inertia[2]),
    ];
    let alpha = mul(&rows, alpha_body);
    let angular = [
        state.angular_velocity[0] + alpha[0] * dt,
        state.angular_velocity[1] + alpha[1] * dt,
        state.angular_velocity[2] + alpha[2] * dt,
    ];
    let rotation = integrate_quat(state.rotation, angular, dt);
    let rows_next = quat_rows(rotation);
    let r0 = mul(&rows, center_of_mass);
    let r1 = mul(&rows_next, center_of_mass);
    let position = [
        state.position[0] + r0[0] + linear[0] * dt - r1[0],
        state.position[1] + r0[1] + linear[1] * dt - r1[1],
        state.position[2] + r0[2] + linear[2] * dt - r1[2],
    ];
    HullFloatState {
        position,
        rotation,
        linear_velocity: linear,
        angular_velocity: angular,
        submerged_volume: forces.submerged_volume,
    }
}

/// FNV-1a 64 over the state's position, rotation, velocities and submerged volume, each `f32`
/// as little-endian IEEE bits. Offset basis `0xcbf29ce484222325`, prime `0x100000001b3`.
#[must_use]
pub fn hull_state_hash(state: &HullFloatState) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for value in state
        .position
        .into_iter()
        .chain(state.rotation)
        .chain(state.linear_velocity)
        .chain(state.angular_velocity)
        .chain(std::iter::once(state.submerged_volume))
    {
        for byte in value.to_le_bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash
}

/// `sqrt` via `libm` 0.2.16 `sqrtf`. A NaN result uses bits `0x7fc0_0000`.
#[must_use]
pub fn det_sqrt(x: f32) -> f32 {
    let r = libm::sqrtf(x);
    if r.is_nan() {
        f32::from_bits(CANONICAL_NAN_BITS)
    } else {
        r
    }
}

struct ClipFrame {
    flow: [f32; 3],
    vel: [f32; 3],
    ang: [f32; 3],
    com: [f32; 3],
}

fn hull_clip(
    hull: &HullMesh,
    n_body: [f32; 3],
    height: f32,
    frame: &ClipFrame,
    density: f32,
) -> (f32, [f32; 3], [f32; 3], [f32; 3]) {
    let ClipFrame {
        flow: flow_body,
        vel: vel_body,
        ang: ang_body,
        com,
    } = *frame;
    let apex = [n_body[0] * height, n_body[1] * height, n_body[2] * height];
    let mut volume = 0.0_f32;
    let mut centroid_sum = [0.0_f32; 3];
    let mut drag = [0.0_f32; 3];
    let mut torque = [0.0_f32; 3];
    for (tri, normal) in hull.triangles.iter().zip(hull.normals.iter()) {
        let a = hull.vertices[tri[0] as usize];
        let b = hull.vertices[tri[1] as usize];
        let c = hull.vertices[tri[2] as usize];
        if ![a, b, c].into_iter().flatten().all(|v| v.is_finite()) {
            continue;
        }
        let da = dot(a, n_body) - height;
        let db = dot(b, n_body) - height;
        let dc = dot(c, n_body) - height;
        let below = i32::from(da < 0.0) + i32::from(db < 0.0) + i32::from(dc < 0.0);
        if below == 0 {
            continue;
        }
        let mut corners = [[0.0_f32; 3]; 8];
        let count = if below == 3 {
            corners[0] = a;
            corners[1] = b;
            corners[2] = c;
            3
        } else {
            let n = clip_corner(a, b, da, db, &mut corners, 0);
            let n = clip_corner(b, c, db, dc, &mut corners, n);
            clip_corner(c, a, dc, da, &mut corners, n)
        };
        if count < 3 {
            continue;
        }
        let c0 = corners[0];
        for k in 2..count {
            let ck = corners[k - 1];
            let cj = corners[k];
            let px = c0[0] - apex[0];
            let py = c0[1] - apex[1];
            let pz = c0[2] - apex[2];
            let rx = ck[0] - apex[0];
            let ry = ck[1] - apex[1];
            let rz = ck[2] - apex[2];
            let kx = cj[0] - apex[0];
            let ky = cj[1] - apex[1];
            let kz = cj[2] - apex[2];
            let det = (px * (ry * kz - rz * ky) + py * (rz * kx - rx * kz) + pz * (rx * ky - ry * kx)) / 6.0;
            if !det.is_finite() {
                continue;
            }
            volume += det;
            centroid_sum[0] += det * (c0[0] + ck[0] + cj[0] + apex[0]);
            centroid_sum[1] += det * (c0[1] + ck[1] + cj[1] + apex[1]);
            centroid_sum[2] += det * (c0[2] + ck[2] + cj[2] + apex[2]);
            let mid = [
                (c0[0] + ck[0] + cj[0]) / 3.0,
                (c0[1] + ck[1] + cj[1]) / 3.0,
                (c0[2] + ck[2] + cj[2]) / 3.0,
            ];
            let arm = sub(mid, com);
            let spin = cross(ang_body, arm);
            let rel = sub(sub(flow_body, vel_body), spin);
            let un = dot(rel, *normal);
            let e1 = sub(ck, c0);
            let e2 = sub(cj, c0);
            let cr = cross(e1, e2);
            let area = 0.5 * det_sqrt(dot(cr, cr));
            if !(area.is_finite() && area > 0.0 && un.is_finite()) {
                continue;
            }
            let coeff = if un < 0.0 { PRESSURE_FRONT } else { PRESSURE_BACK };
            let pressure = 0.5 * density * area * un * un.abs() * coeff;
            let speed = det_sqrt(dot(rel, rel));
            let skin = 0.5 * density * HULL_SKIN * area * speed;
            if !(pressure.is_finite() && skin.is_finite()) {
                continue;
            }
            let piece = add(scale(*normal, pressure), scale(rel, skin));
            drag = add(drag, piece);
            torque = add(torque, cross(arm, piece));
        }
    }
    if volume <= FLAT_VOLUME {
        return (0.0, [0.0; 3], [0.0; 3], [0.0; 3]);
    }
    let scale_c = 1.0 / (4.0 * volume);
    let centroid = scale(centroid_sum, scale_c);
    (volume, centroid, drag, torque)
}

fn clip_corner(a: [f32; 3], b: [f32; 3], da: f32, db: f32, out: &mut [[f32; 3]; 8], n: usize) -> usize {
    let mut n = n;
    if n >= 8 {
        return n;
    }
    if da < 0.0 {
        out[n] = a;
        n += 1;
    }
    if n >= 8 {
        return n;
    }
    if (da < 0.0) != (db < 0.0) {
        let t = da / (da - db);
        out[n] = [
            a[0] + (b[0] - a[0]) * t,
            a[1] + (b[1] - a[1]) * t,
            a[2] + (b[2] - a[2]) * t,
        ];
        n += 1;
    }
    n
}

fn hull_span_radius(hull: &HullMesh, com: [f32; 3]) -> f32 {
    hull.vertices
        .iter()
        .map(|v| {
            let d = sub(*v, com);
            det_sqrt(dot(d, d))
        })
        .fold(0.0_f32, f32::max)
}

fn signed_volume(vertices: &[[f32; 3]], triangles: &[[u32; 3]]) -> f32 {
    let mut volume = 0.0_f32;
    for tri in triangles {
        let a = vertices[tri[0] as usize];
        let b = vertices[tri[1] as usize];
        let c = vertices[tri[2] as usize];
        volume += dot(a, cross(b, c));
    }
    volume / 6.0
}

fn face_normal(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> [f32; 3] {
    let n = cross(sub(b, a), sub(c, a));
    let len = det_sqrt(dot(n, n));
    if len > 0.0 && len.is_finite() {
        scale(n, 1.0 / len)
    } else {
        [0.0; 3]
    }
}

fn quat_rows(q: [f32; 4]) -> [[f32; 3]; 3] {
    let n2 = dot4(q, q);
    let q = if n2 == 0.0 || !n2.is_finite() {
        [0.0, 0.0, 0.0, 1.0]
    } else {
        q
    };
    let (x, y, z, w) = (q[0], q[1], q[2], q[3]);
    let x2 = x + x;
    let y2 = y + y;
    let z2 = z + z;
    let xx = x * x2;
    let xy = x * y2;
    let xz = x * z2;
    let yy = y * y2;
    let yz = y * z2;
    let zz = z * z2;
    let wx = w * x2;
    let wy = w * y2;
    let wz = w * z2;
    [
        [1.0 - yy - zz, xy - wz, xz + wy],
        [xy + wz, 1.0 - xx - zz, yz - wx],
        [xz - wy, yz + wx, 1.0 - xx - yy],
    ]
}

fn integrate_quat(q: [f32; 4], angular: [f32; 3], dt: f32) -> [f32; 4] {
    let q = quat_unit(q);
    let (wx, wy, wz) = (angular[0], angular[1], angular[2]);
    let (qx, qy, qz, qw) = (q[0], q[1], q[2], q[3]);
    let half = 0.5 * dt;
    let dq = [
        half * (wx * qw + wy * qz - wz * qy),
        half * (-wx * qz + wy * qw + wz * qx),
        half * (wx * qy - wy * qx + wz * qw),
        half * (-wx * qx - wy * qy - wz * qz),
    ];
    quat_unit(add4(q, dq))
}

fn quat_unit(q: [f32; 4]) -> [f32; 4] {
    let n2 = dot4(q, q);
    if n2 == 0.0 || !n2.is_finite() {
        return [0.0, 0.0, 0.0, 1.0];
    }
    let inv = 1.0 / det_sqrt(n2);
    scale4(q, inv)
}

fn inv_or_zero(inertia: f32) -> f32 {
    if inertia.is_finite() && inertia > 0.0 {
        1.0 / inertia
    } else {
        0.0
    }
}

fn finite_or_zero(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn dot4(a: [f32; 4], b: [f32; 4]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn add(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn add4(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3]]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn scale(a: [f32; 3], s: f32) -> [f32; 3] {
    [a[0] * s, a[1] * s, a[2] * s]
}

fn scale4(a: [f32; 4], s: f32) -> [f32; 4] {
    [a[0] * s, a[1] * s, a[2] * s, a[3] * s]
}

fn mul(rows: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [dot(rows[0], v), dot(rows[1], v), dot(rows[2], v)]
}

fn mul_t(rows: &[[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    [
        rows[0][0] * v[0] + rows[1][0] * v[1] + rows[2][0] * v[2],
        rows[0][1] * v[0] + rows[1][1] * v[1] + rows[2][1] * v[2],
        rows[0][2] * v[0] + rows[1][2] * v[1] + rows[2][2] * v[2],
    ]
}

/// Equilibrium height of a box center on a plane at y = 0.
///
/// Half-height `hy`, body density `density`, fluid density `fluid`. The center sits at
/// `hy * (1 - 2 * density / fluid)` when `density < fluid`.
#[must_use]
pub fn box_equilibrium_y(half_y: f32, density: f32, fluid: f32) -> f32 {
    half_y * (1.0 - 2.0 * density / fluid)
}

/// World Y of a body-frame `point` when the body origin is at zero.
///
/// `rotation` is `[x, y, z, w]`. A zero-length quaternion is the identity.
#[cfg(test)]
#[must_use]
pub(crate) fn rotated_offset_y(rotation: [f32; 4], point: [f32; 3]) -> f32 {
    mul(&quat_rows(rotation), point)[1]
}

/// Nearest-rank p50 and p95, in nanoseconds, of one [`hull_water_forces`] call.
///
/// The body is `hull_count` copies of a box with half-extents `[0.2, 0.1, 0.08]`, the center on
/// a level plane, moving at 0.2 m/s along X, in sea water. Counts above [`MAX_HULLS`] are cut
/// there. `samples` repetitions. Rank is `ceil(p * n)` and the value is the sample at index
/// `rank - 1` after an ascending sort. The host clock is not an input of [`hull_float_step`].
#[must_use]
pub fn hull_force_cost_ns(hull_count: usize, samples: usize) -> (u128, u128) {
    if samples == 0 {
        return (0, 0);
    }
    let Ok(hull) = HullMesh::box_centered([0.2, 0.1, 0.08]) else {
        return (0, 0);
    };
    let hulls = vec![hull; hull_count.min(MAX_HULLS)];
    let pose = HullPose {
        position: [0.0; 3],
        linear_velocity: [0.2, 0.0, 0.0],
        ..HullPose::default()
    };
    let plane = HullWaterPlane::flat(0.0);
    let mut elapsed = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = std::time::Instant::now();
        let forces = hull_water_forces(&hulls, &pose, &plane, SEA_WATER_DENSITY, 20.0, GRAVITY);
        let ns = start.elapsed().as_nanos();
        std::hint::black_box(forces.force);
        elapsed.push(ns);
    }
    nearest_rank_pair(&mut elapsed)
}

fn nearest_rank_pair(samples: &mut [u128]) -> (u128, u128) {
    samples.sort_unstable();
    let n = samples.len();
    let at = |p: f64| {
        let rank = (p * n as f64).ceil() as usize;
        samples[rank.saturating_sub(1).min(n.saturating_sub(1))]
    };
    (at(0.50), at(0.95))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_box() -> HullMesh {
        HullMesh::box_centered([1.0, 1.0, 1.0]).expect("box")
    }

    fn pose_at(y: f32, velocity: [f32; 3]) -> HullPose {
        HullPose {
            position: [0.0, y, 0.0],
            linear_velocity: velocity,
            ..HullPose::default()
        }
    }

    #[test]
    fn a_closed_box_has_volume_eight_and_a_half_wet_box_has_four() {
        let hull = unit_box();
        assert!((hull.volume() - 8.0).abs() < 1.0e-4, "{}", hull.volume());
        let full = hull_water_forces(
            std::slice::from_ref(&hull),
            &pose_at(0.0, [0.0; 3]),
            &HullWaterPlane::flat(10.0),
            SEA_WATER_DENSITY,
            1.0,
            GRAVITY,
        );
        assert!((full.submerged_volume - 8.0).abs() < 1.0e-3, "{full:?}");
        let buoy = SEA_WATER_DENSITY * GRAVITY * full.submerged_volume;
        assert!(
            (full.force[1] - buoy).abs() < 1.0e-2 * buoy.abs().max(1.0),
            "{full:?}"
        );
        let half = hull_water_forces(
            std::slice::from_ref(&hull),
            &pose_at(0.0, [0.0; 3]),
            &HullWaterPlane::flat(0.0),
            SEA_WATER_DENSITY,
            1.0,
            GRAVITY,
        );
        assert!((half.submerged_volume - 4.0).abs() < 1.0e-3, "{half:?}");
    }

    #[test]
    fn drag_opposes_the_motion_and_a_dry_hull_is_zero() {
        let hull = unit_box();
        let moving = hull_water_forces(
            std::slice::from_ref(&hull),
            &pose_at(0.0, [1.0, 0.0, 0.0]),
            &HullWaterPlane::flat(10.0),
            SEA_WATER_DENSITY,
            1.0,
            GRAVITY,
        );
        assert!(moving.force[0] < 0.0, "{moving:?}");
        let dry = hull_water_forces(
            std::slice::from_ref(&hull),
            &pose_at(5.0, [0.0; 3]),
            &HullWaterPlane::flat(0.0),
            SEA_WATER_DENSITY,
            1.0,
            GRAVITY,
        );
        assert_eq!(dry.submerged_volume, 0.0);
        assert_eq!(dry.force, [0.0; 3]);
    }

    #[test]
    fn inward_winding_is_flipped_to_a_positive_volume() {
        let hull = unit_box();
        let verts: Vec<[f32; 3]> = hull.vertices.clone();
        let mut indices = Vec::new();
        for tri in &hull.triangles {
            indices.extend([tri[0], tri[2], tri[1]]);
        }
        let flipped = HullMesh::from_triangles(&verts, &indices).expect("flipped");
        assert!((flipped.volume() - hull.volume()).abs() < 1.0e-4);
    }

    #[test]
    fn bad_meshes_are_refused() {
        assert_eq!(
            HullMesh::from_triangles(&[], &[]).expect_err("empty"),
            HullMeshError::Empty
        );
        assert_eq!(
            HullMesh::from_triangles(&[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], &[0, 1, 2])
                .expect_err("flat"),
            HullMeshError::Flat
        );
        assert_eq!(
            HullMesh::from_triangles(&[[f32::NAN, 0.0, 0.0]], &[0, 0, 0]).expect_err("non-finite"),
            HullMeshError::NotFinite
        );
        let v = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        assert_eq!(
            HullMesh::from_triangles(&v, &[0, 1, 9]).expect_err("index"),
            HullMeshError::Index
        );
    }

    #[test]
    fn the_same_steps_match_bit_for_bit() {
        let hull = HullMesh::box_centered([0.5, 0.25, 0.2]).expect("box");
        let mass = 500.0 * hull.volume();
        let inv = solid_box_inv_inertia([0.5, 0.25, 0.2], mass, [0.0; 3]);
        let run = || {
            hull_float_steps(
                std::slice::from_ref(&hull),
                HullFloatState::at([0.0, 0.1, 0.0]),
                &HullWaterPlane::flat(0.0),
                &float_body(mass, inv, [0.0; 3]),
                1.0 / 64.0,
                32,
            )
        };
        let a = run();
        let b = run();
        assert_eq!(a.position.map(f32::to_bits), b.position.map(f32::to_bits));
        assert_eq!(a.rotation.map(f32::to_bits), b.rotation.map(f32::to_bits));
        assert_eq!(
            a.linear_velocity.map(f32::to_bits),
            b.linear_velocity.map(f32::to_bits)
        );
        assert_eq!(
            a.angular_velocity.map(f32::to_bits),
            b.angular_velocity.map(f32::to_bits)
        );
        assert_eq!(a.submerged_volume.to_bits(), b.submerged_volume.to_bits());
        assert_eq!(hull_state_hash(&a), hull_state_hash(&b));
        // Cross-arch pin of this 32-step box. A mismatch prints the hash to record.
        const PIN: u64 = 0xc1d6_763d_b7f2_3f14;
        let hash = hull_state_hash(&a);
        assert_eq!(hash, PIN, "record this hash: {hash:#018x}");
    }

    fn settle_box(half: [f32; 3], density: f32, steps: u32, y0: f32) -> HullFloatState {
        let hull = HullMesh::box_centered(half).expect("box");
        let mass = density * hull.volume();
        let inv = solid_box_inv_inertia(half, mass, [0.0; 3]);
        hull_float_steps(
            std::slice::from_ref(&hull),
            HullFloatState::at([0.0, y0, 0.0]),
            &HullWaterPlane::flat(0.0),
            &float_body(mass, inv, [0.0; 3]),
            1.0 / 60.0,
            steps,
        )
    }

    fn float_body(mass: f32, inv: [f32; 3], com: [f32; 3]) -> HullFloatBody {
        HullFloatBody {
            fluid_density: SEA_WATER_DENSITY,
            mass,
            inv_inertia: inv,
            center_of_mass: com,
            gravity: GRAVITY,
        }
    }

    #[test]
    fn wood_floats_and_rock_sinks_in_sea_water() {
        let wood = settle_box([0.4, 0.15, 0.12], 500.0, 600, 0.2);
        let eq = box_equilibrium_y(0.15, 500.0, SEA_WATER_DENSITY);
        assert!(
            (wood.position[1] - eq).abs() < 0.08,
            "wood y {} eq {eq} vy {}",
            wood.position[1],
            wood.linear_velocity[1]
        );
        assert!(wood.linear_velocity[1].abs() < 0.35, "{wood:?}");
        let rock = settle_box([0.2, 0.1, 0.1], 2650.0, 180, 0.3);
        assert!(rock.position[1] < -1.0, "{rock:?}");
        assert!(rock.linear_velocity[1] < 0.0, "{rock:?}");
    }

    #[test]
    fn many_hulls_on_one_body_stay_finite() {
        let hull = HullMesh::box_centered([0.2, 0.1, 0.08]).expect("box");
        for count in [10_usize, 100, 500] {
            let hulls = vec![hull.clone(); count];
            let forces = hull_water_forces(
                &hulls,
                &pose_at(0.0, [0.2, 0.0, 0.0]),
                &HullWaterPlane::flat(0.0),
                SEA_WATER_DENSITY,
                20.0,
                GRAVITY,
            );
            assert!(forces.force.iter().all(|c| c.is_finite()), "{count} {forces:?}");
            assert!(forces.submerged_volume.is_finite());
            assert!(forces.submerged_volume > 0.0, "{count}");
        }
    }

    #[test]
    fn hull_force_cost_reports_p50_and_p95() {
        for count in [10_usize, 100, 500] {
            let (p50, p95) = hull_force_cost_ns(count, 31);
            assert!(p95 >= p50, "{count} p50 {p50} p95 {p95}");
            eprintln!("hull_water_cost hulls={count} samples=31 p50_ns={p50} p95_ns={p95}");
        }
    }
}
