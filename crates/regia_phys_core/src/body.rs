// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/body.c, src/body.h and src/shape.c, MIT licence.
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// Portions ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Body/MotionProperties.inl (per-axis motion locks on the world inverse inertia), MIT licence.
//
// MIT License
//
// Copyright (c) 2026 Erin Catto
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! Bodies, their single shape, mass properties and bounding boxes.
//!
//! The solver core keeps f32 positions. Large worlds (positions past a few kilometres) move to an f64
//! body position with f32 offsets relative to a per-island origin; that plan is recorded in ADR-14211 and
//! is not part of this module.
//!
//! One shape per body: the shape id is the body id. Compound bodies arrive with the shape list.

use crate::constants::{HUGE, SPECULATIVE_DISTANCE};
use crate::float::det_min;
use crate::geom::shape::{MassData, Shape, ShapeKind};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Mat3, Quaternion, Transform, Vec3, mul_add, steiner};
use crate::state::{DetReader, DetStateError, DetWriter};

/// The null index of every id and list position.
pub(crate) const NULL: i32 = -1;

/// How a body moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyType {
    /// Never moves; infinite mass; never colored in the constraint graph.
    Static,
    /// Moved by forces and contacts.
    Dynamic,
    /// Moved only by its own velocities: zero mass, no gravity, never moved by a contact. Pairs only with
    /// dynamic bodies and, like a static body, never takes a color bit in the constraint graph.
    Kinematic,
}

/// Per-axis motion locks in world axes (three linear, three angular).
///
/// Locking a linear axis zeroes inverse mass, forces, gravity and linear velocity along that world
/// axis. Locking an angular axis zeroes the corresponding row and column of the world inverse inertia
/// tensor (keeping it symmetric positive semi-definite), disables gyroscopic torque, and zeroes angular
/// velocity about that axis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct MotionLocks {
    /// Lock translation along world X.
    pub linear_x: bool,
    /// Lock translation along world Y.
    pub linear_y: bool,
    /// Lock translation along world Z.
    pub linear_z: bool,
    /// Lock rotation about world X.
    pub angular_x: bool,
    /// Lock rotation about world Y.
    pub angular_y: bool,
    /// Lock rotation about world Z.
    pub angular_z: bool,
}

impl MotionLocks {
    /// No axes locked.
    pub const NONE: Self = Self {
        linear_x: false,
        linear_y: false,
        linear_z: false,
        angular_x: false,
        angular_y: false,
        angular_z: false,
    };

    /// All three angular axes locked (`fixed_rotation`).
    pub const FIXED_ROTATION: Self = Self {
        linear_x: false,
        linear_y: false,
        linear_z: false,
        angular_x: true,
        angular_y: true,
        angular_z: true,
    };

    /// All six axes locked (no linear or angular motion).
    pub const ALL: Self = Self {
        linear_x: true,
        linear_y: true,
        linear_z: true,
        angular_x: true,
        angular_y: true,
        angular_z: true,
    };

    /// True if no axis is locked.
    #[inline]
    pub const fn is_empty(self) -> bool {
        !(self.linear_x
            || self.linear_y
            || self.linear_z
            || self.angular_x
            || self.angular_y
            || self.angular_z)
    }

    /// True if any linear axis is locked.
    #[inline]
    pub const fn any_linear(self) -> bool {
        self.linear_x || self.linear_y || self.linear_z
    }

    /// True if all three linear axes are locked.
    #[inline]
    pub const fn all_linear(self) -> bool {
        self.linear_x && self.linear_y && self.linear_z
    }

    /// True if any angular axis is locked.
    #[inline]
    pub const fn any_angular(self) -> bool {
        self.angular_x || self.angular_y || self.angular_z
    }

    /// True if all three angular axes are locked.
    #[inline]
    pub const fn all_angular(self) -> bool {
        self.angular_x && self.angular_y && self.angular_z
    }

    /// Bitmask encoding (bits 0..6 = lx, ly, lz, ax, ay, az).
    #[inline]
    pub const fn to_bits(self) -> u8 {
        (self.linear_x as u8)
            | ((self.linear_y as u8) << 1)
            | ((self.linear_z as u8) << 2)
            | ((self.angular_x as u8) << 3)
            | ((self.angular_y as u8) << 4)
            | ((self.angular_z as u8) << 5)
    }

    /// Decode from the 6-bit mask.
    #[inline]
    pub const fn from_bits(bits: u8) -> Self {
        Self {
            linear_x: (bits & 1) != 0,
            linear_y: (bits & 2) != 0,
            linear_z: (bits & 4) != 0,
            angular_x: (bits & 8) != 0,
            angular_y: (bits & 16) != 0,
            angular_z: (bits & 32) != 0,
        }
    }

    /// Zero locked linear components of `v`.
    #[inline]
    pub const fn mask_linear(self, v: Vec3) -> Vec3 {
        Vec3::new(
            if self.linear_x { 0.0 } else { v.x },
            if self.linear_y { 0.0 } else { v.y },
            if self.linear_z { 0.0 } else { v.z },
        )
    }

    /// Per-axis inverse mass vector from scalar `inv_mass`.
    #[inline]
    pub const fn inv_mass_vec(self, inv_mass: f32) -> Vec3 {
        Vec3::new(
            if self.linear_x { 0.0 } else { inv_mass },
            if self.linear_y { 0.0 } else { inv_mass },
            if self.linear_z { 0.0 } else { inv_mass },
        )
    }

    /// Zero locked angular components of `w`.
    #[inline]
    pub const fn mask_angular(self, w: Vec3) -> Vec3 {
        Vec3::new(
            if self.angular_x { 0.0 } else { w.x },
            if self.angular_y { 0.0 } else { w.y },
            if self.angular_z { 0.0 } else { w.z },
        )
    }

    /// Mask both rows and columns of locked angular world axes in `inv_inertia_world`.
    #[inline]
    pub const fn mask_inv_inertia(self, m: Mat3) -> Mat3 {
        if !self.any_angular() {
            return m;
        }
        let cx = if self.angular_x {
            Vec3::ZERO
        } else {
            self.mask_angular(m.cx)
        };
        let cy = if self.angular_y {
            Vec3::ZERO
        } else {
            self.mask_angular(m.cy)
        };
        let cz = if self.angular_z {
            Vec3::ZERO
        } else {
            self.mask_angular(m.cz)
        };
        Mat3 { cx, cy, cz }
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        w.u8(self.to_bits());
    }
}

impl StateHash for MotionLocks {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.to_bits()));
    }
}

/// Surface properties of a shape.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Material {
    /// Coulomb friction coefficient. Pairs mix as `sqrt(a * b)`.
    pub friction: f32,
    /// Restitution (bounce), 0 to 1. Pairs mix as the maximum.
    pub restitution: f32,
    /// Rolling resistance, scaled by the larger radius of the pair. Pairs mix as the maximum.
    pub rolling_resistance: f32,
    /// Surface velocity in shape coordinates (a conveyor belt).
    pub tangent_velocity: Vec3,
}

impl Default for Material {
    fn default() -> Self {
        Self {
            friction: 0.6,
            restitution: 0.0,
            rolling_resistance: 0.0,
            tangent_velocity: Vec3::ZERO,
        }
    }
}

impl Material {
    pub(crate) fn save(self, w: &mut DetWriter) {
        let Self {
            friction,
            restitution,
            rolling_resistance,
            tangent_velocity,
        } = self;
        w.f32(friction);
        w.f32(restitution);
        w.f32(rolling_resistance);
        tangent_velocity.save(w);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            friction: r.f32()?,
            restitution: r.f32()?,
            rolling_resistance: r.f32()?,
            tangent_velocity: Vec3::load(r)?,
        })
    }
}

impl StateHash for Material {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            friction,
            restitution,
            rolling_resistance,
            tangent_velocity,
        } = *self;
        mix.f32(friction);
        mix.f32(restitution);
        mix.f32(rolling_resistance);
        tangent_velocity.hash_into(mix);
    }
}

/// Collision filtering bits and group index (Box3D's `b3Filter`).
///
/// Two shapes with the same non-zero `group_index` always collide when positive and never collide
/// when negative. Otherwise both category/mask bit tests must pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filter {
    /// Bit mask describing what this shape is.
    pub category_bits: u64,
    /// Bit mask describing what categories this shape collides with.
    pub mask_bits: u64,
    /// Non-zero matching groups override bit masks: positive always collides, negative never does.
    pub group_index: i32,
}

impl Filter {
    /// Default filter: category bit 1, collides with every category, no group override.
    pub const DEFAULT: Self = Self {
        category_bits: 1,
        mask_bits: u64::MAX,
        group_index: 0,
    };

    /// Box3D's `b3ShouldShapesCollide`: whether two shapes' filters allow a pair.
    pub fn should_collide(a: Self, b: Self) -> bool {
        if a.group_index == b.group_index && a.group_index != 0 {
            return a.group_index > 0;
        }
        (a.mask_bits & b.category_bits) != 0 && (a.category_bits & b.mask_bits) != 0
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        w.u64(self.category_bits);
        w.u64(self.mask_bits);
        w.i32(self.group_index);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            category_bits: r.u64()?,
            mask_bits: r.u64()?,
            group_index: r.i32()?,
        })
    }
}

impl Default for Filter {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl StateHash for Filter {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.category_bits);
        mix.u64(self.mask_bits);
        mix.u64(i64::from(self.group_index) as u64);
    }
}

/// What a shape takes part in.
///
/// | Role | Contacts | Sensor events | Mass | Scene queries |
/// |------|----------|---------------|------|---------------|
/// | `Solid` | yes | as a visitor | yes | yes |
/// | `Sensor` | no | as the sensor | yes | yes |
/// | `QueryOnly` | no | no | none | yes |
///
/// A `QueryOnly` shape never enters the simulation pair search, contributes zero mass and inertia, and
/// raises no contact, hit or sensor event; raycasts, shape casts, overlaps and closest-point queries
/// still find it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ShapeRole {
    /// A collidable shape (the default).
    #[default]
    Solid,
    /// A sensor; the same as [`ShapeDef::is_sensor`] `= true`.
    Sensor,
    /// Seen only by scene queries.
    QueryOnly,
}

/// Which geometry a scene query tests against.
///
/// Every shape has simple geometry ([`ShapeDef::geometry`]), which the simulation and mass use. A shape
/// may also carry complex query geometry ([`ShapeDef::query_geometry`]), used only by queries that ask
/// for [`QueryGeometry::Complex`]. A shape without query geometry answers a complex query with its
/// simple geometry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum QueryGeometry {
    /// Test the simulation geometry (the default).
    #[default]
    Simple,
    /// Test the query geometry where a shape has one, the simulation geometry otherwise.
    Complex,
}

/// How far, in metres, a shape's query geometry box may extend past its simple geometry box on any
/// side. The bound keeps the complex box close to the box the simulation tracks, so the union box a
/// complex query culls with stays a tight fit.
pub const MAX_QUERY_GEOMETRY_OVERHANG: f32 = 1.0;

/// A shape to attach to a new body.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapeDef {
    /// The collision shape in body coordinates.
    pub geometry: Shape,
    /// Density in kg per cubic metre (only dynamic bodies use it). Sensors still contribute mass if
    /// their density is positive.
    pub density: f32,
    /// Surface properties.
    pub material: Material,
    /// Collision filter (category/mask bits and group index).
    pub filter: Filter,
    /// Sensors report overlap and continuous crossings without generating contact response.
    pub is_sensor: bool,
    /// Enables sensor events for this shape (both sensor and visitor must opt in).
    pub enable_sensor_events: bool,
    /// Enables pre-solve callbacks for discrete contacts and continuous sweeps involving this shape.
    pub enable_pre_solve_events: bool,
    /// Enables custom pair-filter callbacks involving this shape.
    pub enable_custom_filtering: bool,
    /// Enable contact touch begin and end events for this shape (false by default; ignored for
    /// sensors).
    pub enable_contact_events: bool,
    /// Enable contact hit events for this shape (false by default; ignored for sensors).
    pub enable_hit_events: bool,
    /// Optional per-shape user-data word carried in sensor and contact events; when `None`, the
    /// shape inherits [`BodyDef::user_data`].
    pub user_data: Option<u64>,
    /// What the shape takes part in. `is_sensor = true` with the default `Solid` role reads as
    /// `Sensor`; `is_sensor = true` with `QueryOnly` is refused by `World::create_body`.
    pub role: ShapeRole,
    /// Complex geometry seen only by [`QueryGeometry::Complex`] queries, in body coordinates. Mass always
    /// comes from `geometry`. Its box may extend at most [`MAX_QUERY_GEOMETRY_OVERHANG`] past the
    /// `geometry` box on any side.
    pub query_geometry: Option<Shape>,
}

impl ShapeDef {
    /// A non-sensor shape with density 1, default material, and all event switches off.
    pub fn new(geometry: Shape) -> Self {
        Self {
            geometry,
            density: 1.0,
            material: Material::default(),
            filter: Filter::DEFAULT,
            is_sensor: false,
            enable_sensor_events: false,
            enable_pre_solve_events: false,
            enable_custom_filtering: false,
            enable_contact_events: false,
            enable_hit_events: false,
            user_data: None,
            role: ShapeRole::Solid,
            query_geometry: None,
        }
    }

    /// A sensor shape with `is_sensor = true` and `enable_sensor_events = true`.
    pub fn sensor(geometry: Shape) -> Self {
        Self {
            is_sensor: true,
            enable_sensor_events: true,
            ..Self::new(geometry)
        }
    }

    /// The effective role: `Sensor` when `is_sensor` is set on a `Solid` shape, `role` otherwise.
    pub fn effective_role(&self) -> ShapeRole {
        if self.is_sensor && self.role == ShapeRole::Solid {
            ShapeRole::Sensor
        } else {
            self.role
        }
    }
}

/// Everything needed to create a body.
#[derive(Clone, Debug, PartialEq)]
pub struct BodyDef {
    /// Static, kinematic or dynamic.
    pub body_type: BodyType,
    /// World position of the body origin.
    pub position: Vec3,
    /// World rotation.
    pub rotation: Quaternion,
    /// Initial linear velocity of the centre of mass.
    pub linear_velocity: Vec3,
    /// Initial angular velocity.
    pub angular_velocity: Vec3,
    /// Linear damping rate (1/s).
    pub linear_damping: f32,
    /// Angular damping rate (1/s).
    pub angular_damping: f32,
    /// Multiplier on the world gravity.
    pub gravity_scale: f32,
    /// Speed below which the body counts as resting (m/s).
    pub sleep_threshold: f32,
    /// Whether this body may sleep.
    pub enable_sleep: bool,
    /// Skips the per-substep angular speed cap (for wheels and the like).
    pub allow_fast_rotation: bool,
    /// Whether fast motion is handed to continuous collision (the CCD stage).
    pub continuous: bool,
    /// Enables bullet continuous collision against static, kinematic and non-bullet dynamic bodies.
    pub is_bullet: bool,
    /// Multiplier on `min_extent` above which motion triggers continuous collision (default `0.5`).
    pub safety_factor: f32,
    /// Caller user-data word (e.g. the game's entity id), carried in move, contact and sensor events.
    pub user_data: u64,
    /// The body's shape.
    pub shape: ShapeDef,
    /// Create the body asleep: in its own sleeping island, with zero velocity and no wake or sleep
    /// event. Valid only for a dynamic body with `enable_sleep`; creation fails for any other body.
    /// Start-asleep bodies that touch at creation join one sleeping island on the next step and do
    /// not wake each other.
    pub start_asleep: bool,
}

/// Where a body's mass, center of mass and inertia come from.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum MassSource {
    /// Computed from the shape and its density; recomputed when the shape, the density or the
    /// body's scale changes.
    #[default]
    Derived,
    /// Set by the caller and kept across shape and density changes.
    Override {
        /// The caller's mass data. With `rescale` it describes the body at unit scale.
        data: MassData,
        /// Whether `World::set_body_scale` scales `data` with the body. Without it the caller's
        /// values are kept exactly at every scale.
        rescale: bool,
    },
}

impl BodyDef {
    /// A body of `body_type` at `position` with `shape` and Box3D's defaults for the rest.
    pub fn new(body_type: BodyType, position: Vec3, shape: ShapeDef) -> Self {
        Self {
            body_type,
            position,
            rotation: Quaternion::IDENTITY,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            linear_damping: 0.0,
            angular_damping: 0.0,
            gravity_scale: 1.0,
            sleep_threshold: 0.05,
            enable_sleep: true,
            allow_fast_rotation: false,
            continuous: true,
            is_bullet: false,
            safety_factor: DEFAULT_SAFETY_FACTOR,
            user_data: 0,
            shape,
            start_asleep: false,
        }
    }
}

/// Compact local-space bounds cached inline on [`BodyShape`] so per-step AABB updates avoid
/// dereferencing the boxed [`Shape`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum LocalBounds {
    /// Precomputed center and half-extent of a [`Shape::Hull`]'s local box.
    Hull { center: Vec3, extent: Vec3 },
    /// Local center and radius of a [`Shape::Sphere`].
    Sphere { center: Vec3, radius: f32 },
    /// Local endpoints and radius of a [`Shape::Capsule`].
    Capsule {
        center1: Vec3,
        center2: Vec3,
        radius: f32,
    },
    /// General shape (half-space, mesh, height field, compound) delegating to [`Shape::compute_aabb`].
    General,
}

impl LocalBounds {
    #[inline]
    pub fn from_shape(shape: &Shape) -> Self {
        match shape {
            Shape::Hull(h) => Self::Hull {
                center: 0.5 * (h.aabb.lower + h.aabb.upper),
                extent: 0.5 * (h.aabb.upper - h.aabb.lower),
            },
            Shape::Sphere(s) => Self::Sphere {
                center: s.center,
                radius: s.radius,
            },
            Shape::Capsule(c) => Self::Capsule {
                center1: c.center1,
                center2: c.center2,
                radius: c.radius,
            },
            Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => {
                Self::General
            }
        }
    }
}

#[inline]
fn shape_is_finite_convex(shape: &Shape) -> bool {
    match shape {
        Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_) => true,
        Shape::Compound(compound) => compound
            .children()
            .iter()
            .all(|child| shape_is_finite_convex(&child.shape)),
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) => false,
    }
}

/// A body's shape and its broadphase boxes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BodyShape {
    /// The broadphase box; regrown only when `aabb` leaves it.
    pub fat_aabb: Aabb,
    /// The tight box inflated by the speculative distance.
    pub aabb: Aabb,
    /// Inline local bounds for AABB updates without chasing `geometry`.
    pub local_bounds: LocalBounds,
    pub material: Material,
    pub geometry: Box<Shape>,
    /// Complex query geometry. Saved and hashed in the optional world query-geometry section.
    pub query_geometry: Option<Box<Shape>>,
    pub filter: Filter,
    pub user_data: u64,
    pub density: f32,
    pub aabb_margin: f32,
    /// Index into the world's sensor list, or `NULL` when the shape is not a live sensor.
    pub sensor_index: i32,
    pub generation: u16,
    pub shape_kind: ShapeKind,
    pub is_finite_convex: bool,
    pub is_sensor: bool,
    pub enable_sensor_events: bool,
    pub enable_pre_solve_events: bool,
    pub enable_custom_filtering: bool,
    /// Kept out of the pair search, mass and events; seen by queries only. Saved and hashed in the
    /// optional world query-geometry section.
    pub query_only: bool,
    pub enable_contact_events: bool,
    pub enable_hit_events: bool,
}

impl BodyShape {
    pub fn new(
        def: &ShapeDef,
        xf: Transform,
        body_type: BodyType,
        body_user_data: u64,
        generation: u16,
    ) -> Self {
        let aabb = def.geometry.compute_aabb(xf).inflate(SPECULATIVE_DISTANCE);
        let aabb_margin = def.geometry.margin();
        let margin = if body_type == BodyType::Static {
            SPECULATIVE_DISTANCE
        } else {
            aabb_margin
        };
        let local_bounds = LocalBounds::from_shape(&def.geometry);
        let shape_kind = def.geometry.kind();
        let is_finite_convex = shape_is_finite_convex(&def.geometry);
        let is_sensor = def.effective_role() == ShapeRole::Sensor;
        Self {
            fat_aabb: aabb.inflate(margin),
            aabb,
            local_bounds,
            material: def.material,
            geometry: Box::new(def.geometry.clone()),
            query_geometry: def.query_geometry.as_ref().map(|s| Box::new(s.clone())),
            filter: def.filter,
            user_data: def.user_data.unwrap_or(body_user_data),
            density: def.density,
            aabb_margin,
            sensor_index: NULL,
            generation,
            shape_kind,
            is_finite_convex,
            is_sensor,
            enable_sensor_events: def.enable_sensor_events,
            enable_pre_solve_events: def.enable_pre_solve_events,
            enable_custom_filtering: def.enable_custom_filtering,
            query_only: def.role == ShapeRole::QueryOnly,
            enable_contact_events: !is_sensor && def.enable_contact_events,
            enable_hit_events: !is_sensor && def.enable_hit_events,
        }
    }

    /// Replace the shape geometry and refresh its inline bounds and kind cache.
    pub fn set_geometry(&mut self, geometry: Shape) {
        self.local_bounds = LocalBounds::from_shape(&geometry);
        self.shape_kind = geometry.kind();
        self.is_finite_convex = shape_is_finite_convex(&geometry);
        *self.geometry = geometry;
    }

    /// World AABB at `xf`, reusing the already-computed rotation matrix `rot = xf.q.to_matrix()`.
    /// Bit-identical to `self.geometry.compute_aabb(xf)`.
    #[inline]
    pub fn compute_aabb_with_rot(&self, xf: Transform, rot: Mat3) -> Aabb {
        match self.local_bounds {
            LocalBounds::Hull { center, extent } => {
                let m = Mat3 {
                    cx: rot.cx.abs(),
                    cy: rot.cy.abs(),
                    cz: rot.cz.abs(),
                };
                let c = if center == Vec3::ZERO && xf.p.x != 0.0 && xf.p.y != 0.0 && xf.p.z != 0.0 {
                    xf.p
                } else {
                    xf.apply(center)
                };
                let e = m.mul_v(extent);
                Aabb {
                    lower: c - e,
                    upper: c + e,
                }
            }
            LocalBounds::Sphere { center, radius } => {
                let c = xf.apply(center);
                let e = Vec3::new(radius, radius, radius);
                Aabb {
                    lower: c - e,
                    upper: c + e,
                }
            }
            LocalBounds::Capsule {
                center1,
                center2,
                radius,
            } => {
                let a = xf.apply(center1);
                let b = xf.apply(center2);
                let e = Vec3::new(radius, radius, radius);
                Aabb {
                    lower: a.min(b) - e,
                    upper: a.max(b) + e,
                }
            }
            LocalBounds::General => self.geometry.compute_aabb(xf),
        }
    }

    pub fn mass_data(&self) -> MassData {
        self.geometry.mass_data(self.density)
    }

    /// The effective role of the shape.
    pub fn role(&self) -> ShapeRole {
        if self.query_only {
            ShapeRole::QueryOnly
        } else if self.is_sensor {
            ShapeRole::Sensor
        } else {
            ShapeRole::Solid
        }
    }

    /// The geometry a query of `mode` tests, and whether it is the complex query geometry.
    pub fn query_shape(&self, mode: QueryGeometry) -> (&Shape, bool) {
        match (mode, self.query_geometry.as_deref()) {
            (QueryGeometry::Complex, Some(complex)) => (complex, true),
            _ => (&self.geometry, false),
        }
    }

    /// The box a query of `mode` culls with at `xf`: the simple box, or under `Complex` the union of
    /// the simple and query geometry boxes.
    pub fn query_aabb(&self, xf: Transform, mode: QueryGeometry) -> Aabb {
        let simple = self.geometry.compute_aabb(xf);
        match (mode, self.query_geometry.as_deref()) {
            (QueryGeometry::Complex, Some(complex)) => simple.union(complex.compute_aabb(xf)),
            _ => simple,
        }
    }

    /// True when the shape is query-only or carries query geometry: the world then writes the
    /// optional query-geometry section.
    pub fn has_query_state(&self) -> bool {
        self.query_only || self.query_geometry.is_some()
    }

    /// Mix the query-only flag and query geometry into `mix`.
    pub fn hash_query_state(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.query_only));
        match self.query_geometry.as_deref() {
            Some(shape) => {
                mix.u64(1);
                shape.hash_into(mix);
            }
            None => mix.u64(0),
        }
    }

    /// Write the fields of [`BodyShape::hash_query_state`] in the same order.
    pub fn save_query_state(&self, w: &mut DetWriter) {
        w.bool(self.query_only);
        match self.query_geometry.as_deref() {
            Some(shape) => {
                w.bool(true);
                shape.save(w);
            }
            None => w.bool(false),
        }
    }

    /// Read the fields written by [`BodyShape::save_query_state`].
    pub fn load_query_state(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        self.query_only = r.bool()?;
        self.query_geometry = if r.bool()? {
            Some(Box::new(Shape::load(r)?))
        } else {
            None
        };
        Ok(())
    }

    fn save(&self, w: &mut DetWriter) {
        let Self {
            geometry,
            local_bounds: _,
            shape_kind: _,
            is_finite_convex: _,
            density,
            material,
            // Written by `Body::save_ccd_state` into the optional world CCD section.
            filter: _,
            is_sensor: _,
            enable_sensor_events: _,
            enable_pre_solve_events: _,
            enable_custom_filtering: _,
            // Rebuilt from the world's sensor list on load.
            sensor_index: _,
            // Written by `Body::save_event_state` and `Body::save_complete_state` into their optional sections.
            enable_contact_events: _,
            enable_hit_events: _,
            user_data: _,
            generation: _,
            // Written by `BodyShape::save_query_state` into the optional query-geometry section.
            query_only: _,
            query_geometry: _,
            aabb,
            fat_aabb,
            aabb_margin,
        } = self;
        geometry.save(w);
        w.f32(*density);
        material.save(w);
        aabb.save(w);
        fat_aabb.save(w);
        w.f32(*aabb_margin);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let geometry = Shape::load(r)?;
        let local_bounds = LocalBounds::from_shape(&geometry);
        let shape_kind = geometry.kind();
        let is_finite_convex = shape_is_finite_convex(&geometry);
        Ok(Self {
            geometry: Box::new(geometry),
            local_bounds,
            shape_kind,
            is_finite_convex,
            density: r.f32()?,
            material: Material::load(r)?,
            filter: Filter::DEFAULT,
            is_sensor: false,
            enable_sensor_events: false,
            enable_pre_solve_events: false,
            enable_custom_filtering: false,
            query_only: false,
            query_geometry: None,
            aabb: Aabb::load(r)?,
            fat_aabb: Aabb::load(r)?,
            aabb_margin: r.f32()?,
            // Filled from the world's optional event section.
            sensor_index: NULL,
            enable_contact_events: false,
            enable_hit_events: false,
            user_data: 0,
            generation: 0,
        })
    }
}

impl StateHash for BodyShape {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            geometry,
            local_bounds: _,
            shape_kind: _,
            is_finite_convex: _,
            density,
            material,
            // Filter and event flags are folded by `Body::hash_ccd_state`, which the world hash
            // reads only when a body differs from the pre-CCD default.
            filter: _,
            is_sensor: _,
            enable_sensor_events: _,
            enable_pre_solve_events: _,
            enable_custom_filtering: _,
            // Derived from the world's sensor list, which the world hash folds.
            sensor_index: _,
            // Folded by `Body::hash_event_metadata` and `Body::hash_complete_state` only when non-default.
            enable_contact_events: _,
            enable_hit_events: _,
            user_data: _,
            generation: _,
            // Folded by `BodyShape::hash_query_state` only when the world has query state.
            query_only: _,
            query_geometry: _,
            aabb,
            fat_aabb,
            aabb_margin,
        } = self;
        geometry.hash_into(mix);
        mix.f32(*density);
        material.hash_into(mix);
        aabb.hash_into(mix);
        fat_aabb.hash_into(mix);
        mix.f32(*aabb_margin);
    }
}

/// Default continuous-collision safety factor of [`BodyDef::safety_factor`].
pub(crate) const DEFAULT_SAFETY_FACTOR: f32 = 0.5;

/// One body: Box3D's `b3Body`, `b3BodySim` and `b3BodyState` in one record, indexed by body id.
///
/// Fields accessed on every contact/body lookup (`prepare`, `support`, `collide`, `finalize`,
/// facade pose read-back) sit at the front of the struct so random per-body reads touch 2-3 cache
/// lines instead of striding across cold metadata and shape geometry.
#[repr(C)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Body {
    // --- Hot cache line 0 (64 B): pose, mass, set/local index, solver flags ---
    pub transform: Transform,
    pub center: Vec3,
    pub inv_mass: f32,
    /// The solver set: 0 static, 1 disabled, 2 awake, 3 and up sleeping.
    pub set_index: i32,
    /// Position in the set's body list.
    pub local_index: i32,
    pub body_type: BodyType,
    /// Contact dominance group. A strictly higher dynamic group is not moved by a contact against
    /// a lower one. A static or kinematic body outranks every dynamic group. Zero is the default
    /// and is stored only in the optional dominance section.
    pub dominance: i8,
    pub had_time_of_impact: bool,
    /// True when the last finalize handed this body to the CCD stage.
    pub is_fast: bool,
    /// Per-axis world motion locks; [`MotionLocks::NONE`] keeps the scalar solver path.
    pub motion_locks: MotionLocks,
    /// False once destroyed (the id is on the free list).
    pub alive: bool,
    pub enable_sleep: bool,

    // --- Hot cache line 1 (64 B): world inertia, velocities, island index ---
    pub inv_inertia_world: Mat3,
    pub linear_velocity: Vec3,
    pub angular_velocity: Vec3,
    /// Position in the island's body list (read on every contact in support gather).
    pub island_index: i32,

    // --- Cache line 2 (64 B): extents, step deltas, island id, gravity scale, remaining flags ---
    pub local_center: Vec3,
    pub max_extent: Vec3,
    pub delta_position: Vec3,
    pub delta_rotation: Quaternion,
    pub island_id: i32,
    pub gravity_scale: f32,
    pub allow_fast_rotation: bool,
    pub continuous: bool,
    pub is_bullet: bool,
    pub gyroscopic: bool,

    // --- Shape (starts with fat_aabb / aabb / local_bounds) ---
    pub shape: BodyShape,

    // --- Warm/cold sim & bookkeeping ---
    pub center0: Vec3,
    pub rotation0: Quaternion,
    pub inv_inertia_local: Mat3,
    pub force: Vec3,
    pub torque: Vec3,
    pub mass: f32,
    pub min_extent: f32,
    pub safety_factor: f32,
    pub linear_damping: f32,
    pub angular_damping: f32,
    pub sleep_threshold: f32,
    pub sleep_time: f32,
    /// Head of the contact edge list: `(contact_id << 1) | edge`.
    pub head_contact_key: i32,
    pub contact_count: i32,
    /// Collision group: `0` allows normal pair tests; equal negative values suppress a pair.
    /// Stored on the body until collision filters are attached to individual shapes.
    pub collision_group: i32,
    /// Transient index into the current step's `body_move` buffer so sleep can mark `fell_asleep`.
    pub body_move_index: i32,
    pub inertia: Mat3,
    /// Per-axis scale applied to `base_geometry`.
    pub scale: Vec3,
    pub user_data: u64,
    /// Where the mass comes from when overridden (`None` = [`MassSource::Derived`]).
    pub mass_override: Option<Box<(MassData, bool)>>,
    /// The unscaled geometry while `scale` is not one; `None` at unit scale.
    pub base_geometry: Option<Box<Shape>>,
    pub generation: u16,
}

impl Body {
    pub fn new(def: &BodyDef, generation: u16) -> Self {
        let rotation = def.rotation.normalize();
        let transform = Transform::new(def.position, rotation);
        // Static bodies never move; kinematic and dynamic bodies start at the def's velocities.
        let moving = def.body_type != BodyType::Static;
        let mut body = Self {
            alive: true,
            body_type: def.body_type,
            set_index: NULL,
            local_index: NULL,
            island_id: NULL,
            island_index: NULL,
            head_contact_key: NULL,
            contact_count: 0,
            sleep_threshold: def.sleep_threshold,
            sleep_time: 0.0,
            enable_sleep: def.enable_sleep,
            allow_fast_rotation: def.allow_fast_rotation,
            continuous: def.continuous,
            is_bullet: def.is_bullet,
            had_time_of_impact: false,
            safety_factor: def.safety_factor,
            gyroscopic: false,
            is_fast: false,
            collision_group: 0,
            motion_locks: MotionLocks::NONE,
            transform,
            center: def.position,
            center0: def.position,
            rotation0: rotation,
            local_center: Vec3::ZERO,
            force: Vec3::ZERO,
            torque: Vec3::ZERO,
            mass: 0.0,
            inv_mass: 0.0,
            inertia: Mat3::ZERO,
            inv_inertia_local: Mat3::ZERO,
            inv_inertia_world: Mat3::ZERO,
            min_extent: HUGE,
            max_extent: Vec3::ZERO,
            linear_damping: def.linear_damping,
            angular_damping: def.angular_damping,
            gravity_scale: def.gravity_scale,
            dominance: 0,
            linear_velocity: if moving { def.linear_velocity } else { Vec3::ZERO },
            angular_velocity: if moving { def.angular_velocity } else { Vec3::ZERO },
            delta_position: Vec3::ZERO,
            delta_rotation: Quaternion::IDENTITY,
            user_data: def.user_data,
            generation,
            body_move_index: NULL,
            shape: BodyShape::new(&def.shape, transform, def.body_type, def.user_data, generation),
            mass_override: None,
            scale: UNIT_SCALE,
            base_geometry: None,
        };
        body.update_mass_data();
        body
    }

    /// A dead placeholder slot for sparse id allocation (`create_body_with_id`).
    pub fn dead_slot(generation: u16) -> Self {
        let def = BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        let mut body = Self::new(&def, generation);
        body.alive = false;
        body.set_index = NULL;
        body.local_index = NULL;
        // An inverted box overlaps nothing, so the broadphase never pairs an unused slot.
        let empty = Aabb {
            lower: Vec3::new(HUGE, HUGE, HUGE),
            upper: Vec3::new(-HUGE, -HUGE, -HUGE),
        };
        body.shape.aabb = empty;
        body.shape.fat_aabb = empty;
        body
    }

    /// Whether this body participates in solid contact pairs.
    #[inline]
    pub fn can_collide(&self) -> bool {
        self.alive && self.set_index != crate::island::DISABLED_SET && !self.shape.is_sensor
    }

    /// Whether this body carries any non-default event, generation or user-data metadata.
    ///
    /// The sensor and sensor-event switches live in the continuous-collision state
    /// ([`Body::has_non_default_ccd_state`]) and the sensor index is rebuilt from the world's sensor
    /// list on load; only the contact and hit switches are counted here.
    #[inline]
    pub fn has_event_metadata(&self) -> bool {
        self.user_data != 0
            || self.generation != 0
            || self.shape.user_data != 0
            || self.shape.generation != 0
            || self.shape.enable_contact_events
            || self.shape.enable_hit_events
    }

    /// Fold the body's event, generation and user-data metadata into `mix`, in
    /// [`Body::save_event_state`] order.
    pub fn hash_event_metadata(&self, mix: &mut Mix) {
        mix.u64(self.user_data);
        mix.u64(u64::from(self.generation));
        mix.u64(self.shape.user_data);
        mix.u64(u64::from(self.shape.generation));
        mix.u64(u64::from(self.shape.enable_contact_events));
        mix.u64(u64::from(self.shape.enable_hit_events));
    }

    /// Write the event, generation and user-data metadata, in
    /// [`Body::hash_event_metadata`] order.
    pub fn save_event_state(&self, w: &mut DetWriter) {
        w.u64(self.user_data);
        w.u16(self.generation);
        w.u64(self.shape.user_data);
        w.u16(self.shape.generation);
        w.bool(self.shape.enable_contact_events);
        w.bool(self.shape.enable_hit_events);
    }

    /// Read the fields written by [`Body::save_event_state`] into this body.
    pub fn load_event_state(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        self.user_data = r.u64()?;
        self.generation = r.u16()?;
        self.shape.user_data = r.u64()?;
        self.shape.generation = r.u16()?;
        self.shape.enable_contact_events = r.bool()?;
        self.shape.enable_hit_events = r.bool()?;
        if self.shape.is_sensor && (self.shape.enable_contact_events || self.shape.enable_hit_events) {
            return Err(DetStateError::bad_value(
                "sensor shape with contact or hit events",
            ));
        }
        Ok(())
    }

    /// Box3D's `b3UpdateBodyMassData` for a single shape, with `b3UpdateIsotropicInertia` and
    /// `b3UpdateInverseInertia`.
    fn update_mass_data(&mut self) {
        self.mass = 0.0;
        self.inv_mass = 0.0;
        self.inertia = Mat3::ZERO;
        self.inv_inertia_local = Mat3::ZERO;
        self.inv_inertia_world = Mat3::ZERO;
        self.local_center = Vec3::ZERO;
        self.min_extent = HUGE;
        self.max_extent = Vec3::ZERO;
        self.gyroscopic = false;
        if self.body_type != BodyType::Dynamic {
            self.center = self.transform.p;
            self.center0 = self.center;
            // A kinematic body needs its extents for the sleep test; its centre is the origin.
            if self.body_type == BodyType::Kinematic {
                let (min_extent, max_extent) = self.shape.geometry.extent(Vec3::ZERO);
                self.min_extent = det_min(self.min_extent, min_extent);
                self.max_extent = self.max_extent.max(max_extent);
            }
            return;
        }
        if let Some(derived) = self.derived_mass() {
            self.mass = derived.mass;
            self.inv_mass = 1.0 / derived.mass;
            self.local_center = derived.center;
            self.inertia = derived.inertia;
        }
        let det = self.inertia.determinant();
        if det.is_finite() && det > 0.0 {
            let inv_local = self.inertia.inverse_t();
            if inv_local.cx.is_finite() && inv_local.cy.is_finite() && inv_local.cz.is_finite() {
                let r = self.transform.q.to_matrix();
                let inv_world = self
                    .motion_locks
                    .mask_inv_inertia(r.mul_m(inv_local).mul_m(r.transpose()));
                if inv_world.cx.is_finite() && inv_world.cy.is_finite() && inv_world.cz.is_finite() {
                    self.inv_inertia_local = inv_local;
                    self.inv_inertia_world = inv_world;
                }
            }
        }
        let (min_extent, max_extent) = self.shape.geometry.extent(self.local_center);
        self.min_extent = det_min(self.min_extent, min_extent);
        self.max_extent = self.max_extent.max(max_extent);
        self.center = self.transform.apply(self.local_center);
        self.center0 = self.center;
        self.update_isotropic_inertia();
    }

    /// The mass, local center of mass and central inertia the shape and density give a dynamic
    /// body, or `None` when the shape has no mass at its density. A query-only shape carries no
    /// mass, so the body keeps zero mass and inertia.
    fn derived_mass(&self) -> Option<MassData> {
        let md = self.shape.mass_data();
        let density = self.shape.density;
        if self.shape.query_only
            || !(density.is_finite()
                && density > 0.0
                && md.mass.is_finite()
                && md.mass > 0.0
                && (1.0 / md.mass).is_finite()
                && md.center.is_finite()
                && md.inertia.cx.is_finite()
                && md.inertia.cy.is_finite()
                && md.inertia.cz.is_finite())
        {
            return None;
        }
        let local_center = mul_add(Vec3::ZERO, md.mass, md.center);
        let rotational_inertia = md.inertia.add_m(steiner(md.mass, md.center));
        let inv_mass = 1.0 / md.mass;
        let center = local_center.scale(inv_mass);
        // Shift the origin inertia back to the centre of mass.
        let inertia = rotational_inertia.add_m(steiner(md.mass, center).scale(-1.0));
        if !(center.is_finite() && inertia.cx.is_finite() && inertia.cy.is_finite() && inertia.cz.is_finite())
        {
            return None;
        }
        Some(MassData {
            mass: md.mass,
            center,
            inertia,
        })
    }

    /// Current mass source (`Derived` when `mass_override` is `None`).
    #[inline]
    pub(crate) fn mass_source(&self) -> MassSource {
        match self.mass_override.as_deref() {
            None => MassSource::Derived,
            Some(&(data, rescale)) => MassSource::Override { data, rescale },
        }
    }

    /// Set the mass source, boxing only when an explicit override is installed.
    #[inline]
    pub(crate) fn set_mass_source(&mut self, source: MassSource) {
        self.mass_override = match source {
            MassSource::Derived => None,
            MassSource::Override { data, rescale } => Some(Box::new((data, rescale))),
        };
    }

    /// Recompute a [`MassSource::Derived`] body's mass from its shape. Override bodies keep theirs.
    pub(crate) fn refresh_derived_mass(&mut self) {
        if self.mass_override.is_none() {
            self.update_mass_data();
        }
    }

    /// The mass data the body's override asks for at its current scale, or `None` for a derived
    /// body.
    pub(crate) fn override_mass(&self) -> Option<MassData> {
        match self.mass_override.as_deref() {
            None => None,
            Some(&(data, false)) => Some(data),
            Some(&(data, true)) => Some(scale_mass_data(data, self.scale)),
        }
    }

    /// Whether the live mass, local center and inertia are bit-equal to `data`.
    fn live_mass_is(&self, data: &MassData) -> bool {
        self.mass.to_bits() == data.mass.to_bits()
            && vec_bits_eq(self.local_center, data.center)
            && vec_bits_eq(self.inertia.cx, data.inertia.cx)
            && vec_bits_eq(self.inertia.cy, data.inertia.cy)
            && vec_bits_eq(self.inertia.cz, data.inertia.cz)
    }

    /// The mass source the main body record implies when the optional mass-and-scale section has
    /// no entry for this body: derived when the live mass equals the shape's derived mass (or the
    /// body is not dynamic), otherwise an override of the live values without rescale.
    pub(crate) fn implied_mass_source(&self) -> MassSource {
        if self.body_type != BodyType::Dynamic {
            return MassSource::Derived;
        }
        let derived = self.derived_mass().unwrap_or(MassData {
            mass: 0.0,
            center: Vec3::ZERO,
            inertia: Mat3::ZERO,
        });
        if self.live_mass_is(&derived) {
            MassSource::Derived
        } else {
            MassSource::Override {
                data: MassData {
                    mass: self.mass,
                    center: self.local_center,
                    inertia: self.inertia,
                },
                rescale: false,
            }
        }
    }

    /// Whether the body's mass source or scale must be stored in the world's optional
    /// mass-and-scale section: [`Body::implied_mass_source`] cannot rebuild it from the main record.
    pub(crate) fn has_mass_scale_state(&self) -> bool {
        let src = self.mass_source();
        !vec_bits_eq(self.scale, UNIT_SCALE)
            || self.base_geometry.is_some()
            || matches!(src, MassSource::Override { rescale: true, .. })
            || src != self.implied_mass_source()
    }

    /// Fold the mass source, scale and base geometry into `mix`, in
    /// [`Body::save_mass_scale_state`] order.
    pub(crate) fn hash_mass_scale_state(&self, mix: &mut Mix) {
        match self.mass_source() {
            MassSource::Derived => mix.u64(0),
            MassSource::Override { data, rescale } => {
                mix.u64(1);
                mix.f32(data.mass);
                data.center.hash_into(mix);
                data.inertia.hash_into(mix);
                mix.u64(u64::from(rescale));
            }
        }
        self.scale.hash_into(mix);
        match self.base_geometry.as_deref() {
            None => mix.u64(0),
            Some(base) => {
                mix.u64(1);
                base.hash_into(mix);
            }
        }
    }

    /// Write the mass source, scale and base geometry, in [`Body::hash_mass_scale_state`] order.
    pub(crate) fn save_mass_scale_state(&self, w: &mut DetWriter) {
        match self.mass_source() {
            MassSource::Derived => w.u32(0),
            MassSource::Override { data, rescale } => {
                w.u32(1);
                w.f32(data.mass);
                data.center.save(w);
                data.inertia.save(w);
                w.bool(rescale);
            }
        }
        self.scale.save(w);
        match self.base_geometry.as_deref() {
            None => w.bool(false),
            Some(base) => {
                w.bool(true);
                base.save(w);
            }
        }
    }

    /// Read the fields written by [`Body::save_mass_scale_state`] into this body.
    pub(crate) fn load_mass_scale_state(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        let source = match r.u32()? {
            0 => MassSource::Derived,
            1 => {
                let data = MassData {
                    mass: r.f32()?,
                    center: Vec3::load(r)?,
                    inertia: Mat3::load(r)?,
                };
                if !(data.mass.is_finite() && data.mass > 0.0 && data.center.is_finite()) {
                    return Err(DetStateError::bad_value("mass override"));
                }
                MassSource::Override {
                    data,
                    rescale: r.bool()?,
                }
            }
            k => return Err(DetStateError::bad_value(format_args!("mass source {k}"))),
        };
        self.set_mass_source(source);
        let scale = Vec3::load(r)?;
        if !scale_is_valid(scale) {
            return Err(DetStateError::bad_value("body scale"));
        }
        self.scale = scale;
        self.base_geometry = if r.bool()? {
            let base = Shape::load(r)?;
            if !base.is_valid() {
                return Err(DetStateError::bad_value("body base geometry"));
            }
            Some(Box::new(base))
        } else {
            None
        };
        if vec_bits_eq(scale, UNIT_SCALE) != self.base_geometry.is_none() {
            return Err(DetStateError::bad_value("body scale without base geometry"));
        }
        if !self.has_mass_scale_state() {
            return Err(DetStateError::bad_value(
                "mass and scale entry holds only defaults",
            ));
        }
        Ok(())
    }

    /// Override a dynamic body's mass, local center of mass and body-space inertia tensor
    /// (used by ragdoll inertia conditioning). Returns `false` if the body is not dynamic, the
    /// mass data is invalid, or its mass or inertia is too small to invert.
    pub(crate) fn set_mass_data(&mut self, md: MassData) -> bool {
        if self.body_type != BodyType::Dynamic {
            return false;
        }
        let det = md.inertia.determinant();
        let scale = md.inertia.cx.x.abs() + md.inertia.cy.y.abs() + md.inertia.cz.z.abs();
        let symmetry_tolerance = 1.0e-6 * scale;
        if !md.mass.is_finite()
            || md.mass <= 0.0
            || !md.center.is_finite()
            || !md.inertia.cx.is_finite()
            || !md.inertia.cy.is_finite()
            || !md.inertia.cz.is_finite()
            || !det.is_finite()
            || det <= 0.0
            || md.inertia.cx.x <= 0.0
            || md.inertia.cx.x * md.inertia.cy.y - md.inertia.cy.x * md.inertia.cx.y <= 0.0
            || (md.inertia.cx.y - md.inertia.cy.x).abs() > symmetry_tolerance
            || (md.inertia.cx.z - md.inertia.cz.x).abs() > symmetry_tolerance
            || (md.inertia.cy.z - md.inertia.cz.y).abs() > symmetry_tolerance
        {
            return false;
        }
        let inverse = md.inertia.inverse_t();
        if inverse == Mat3::ZERO
            || !inverse.cx.is_finite()
            || !inverse.cy.is_finite()
            || !inverse.cz.is_finite()
        {
            return false;
        }
        let r = self.transform.q.to_matrix();
        let inverse_world = r.mul_m(inverse).mul_m(r.transpose());
        let inv_mass = 1.0 / md.mass;
        if !inv_mass.is_finite()
            || !inverse_world.cx.is_finite()
            || !inverse_world.cy.is_finite()
            || !inverse_world.cz.is_finite()
        {
            return false;
        }
        self.mass = md.mass;
        self.inv_mass = inv_mass;
        self.local_center = md.center;
        self.inertia = md.inertia;
        self.inv_inertia_local = inverse;
        self.inv_inertia_world = self.motion_locks.mask_inv_inertia(inverse_world);
        let (min_extent, max_extent) = self.shape.geometry.extent(self.local_center);
        self.min_extent = min_extent;
        self.max_extent = max_extent;
        self.center = self.transform.apply(self.local_center);
        self.center0 = self.center;
        self.update_isotropic_inertia();
        true
    }

    /// Rotate `inv_inertia_local` into world axes using `rot = q.to_matrix()` and zero locked
    /// angular axes. Bit-identical to [`Self::world_inv_inertia_at`].
    #[inline]
    pub(crate) fn world_inv_inertia_with_rot(&self, rot: Mat3) -> Mat3 {
        self.motion_locks
            .mask_inv_inertia(self.inv_inertia_local.rotate_tensor(rot))
    }

    /// Rotate `inv_inertia_local` into world axes at `q` and zero the rows and columns of locked
    /// angular axes. With no angular lock the result is the plain rotated tensor, bit for bit.
    pub(crate) fn world_inv_inertia_at(&self, q: Quaternion) -> Mat3 {
        self.world_inv_inertia_with_rot(q.to_matrix())
    }

    /// Box3D's `b3UpdateIsotropicInertia` with the default tolerance 0.2: the gyroscopic solve runs only
    /// when no angular axis is locked and the principal inertias differ by more than the tolerance.
    pub(crate) fn update_isotropic_inertia(&mut self) {
        if self.motion_locks.any_angular() {
            self.gyroscopic = false;
            return;
        }
        let tolerance = 0.2_f32;
        let i = self.inertia;
        let mean = (i.cx.x + i.cy.y + i.cz.z) / 3.0;
        let dx = i.cx.x - mean;
        let dy = i.cy.y - mean;
        let dz = i.cz.z - mean;
        let off = i.cy.x * i.cy.x + i.cz.x * i.cz.x + i.cz.y * i.cz.y;
        let deviation = dx * dx + dy * dy + dz * dz + 2.0 * off;
        self.gyroscopic = 2.0 * deviation > 3.0 * tolerance * tolerance * mean * mean;
    }

    pub fn is_dynamic(&self) -> bool {
        self.body_type == BodyType::Dynamic
    }

    /// True when any continuous-collision, filter or sensor field differs from the pre-CCD default.
    pub fn has_non_default_ccd_state(&self) -> bool {
        self.is_bullet
            || self.had_time_of_impact
            || self.safety_factor.to_bits() != DEFAULT_SAFETY_FACTOR.to_bits()
            || self.shape.is_sensor
            || self.shape.enable_sensor_events
            || self.shape.enable_pre_solve_events
            || self.shape.enable_custom_filtering
            || self.shape.filter != Filter::DEFAULT
    }

    /// Mix the continuous-collision, filter and sensor fields into `mix`.
    pub fn hash_ccd_state(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.is_bullet));
        mix.u64(u64::from(self.had_time_of_impact));
        mix.f32(self.safety_factor);
        mix.u64(u64::from(self.shape.is_sensor));
        mix.u64(u64::from(self.shape.enable_sensor_events));
        mix.u64(u64::from(self.shape.enable_pre_solve_events));
        mix.u64(u64::from(self.shape.enable_custom_filtering));
        self.shape.filter.hash_into(mix);
    }

    /// Write the continuous-collision, filter and sensor fields, in [`Body::hash_ccd_state`] order.
    pub fn save_ccd_state(&self, w: &mut DetWriter) {
        w.bool(self.is_bullet);
        w.bool(self.had_time_of_impact);
        w.f32(self.safety_factor);
        w.bool(self.shape.is_sensor);
        w.bool(self.shape.enable_sensor_events);
        w.bool(self.shape.enable_pre_solve_events);
        w.bool(self.shape.enable_custom_filtering);
        self.shape.filter.save(w);
    }

    /// Read the fields written by [`Body::save_ccd_state`] into this body.
    pub fn load_ccd_state(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        self.is_bullet = r.bool()?;
        self.had_time_of_impact = r.bool()?;
        let safety_factor = r.f32()?;
        if !(safety_factor.is_finite() && safety_factor >= 0.0) {
            return Err(DetStateError::bad_value("body safety factor"));
        }
        self.safety_factor = safety_factor;
        self.shape.is_sensor = r.bool()?;
        self.shape.enable_sensor_events = r.bool()?;
        self.shape.enable_pre_solve_events = r.bool()?;
        self.shape.enable_custom_filtering = r.bool()?;
        self.shape.filter = Filter::load(r)?;
        Ok(())
    }

    /// True when the motion locks or the user data differ from their defaults.
    pub fn has_non_default_complete_state(&self) -> bool {
        !self.motion_locks.is_empty() || self.user_data != 0
    }

    /// Mix the motion locks and the user data into `mix`.
    pub fn hash_complete_state(&self, mix: &mut Mix) {
        self.motion_locks.hash_into(mix);
        mix.u64(self.user_data);
    }

    /// Write the motion locks and the user data, in [`Body::hash_complete_state`] order.
    pub fn save_complete_state(&self, w: &mut DetWriter) {
        self.motion_locks.save(w);
        w.u64(self.user_data);
    }

    /// Read the fields written by [`Body::save_complete_state`] into this body. Lock bits above the
    /// six axes are rejected.
    pub fn load_complete_state(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        let bits = r.u8()?;
        if bits & !0x3f != 0 {
            return Err(DetStateError::bad_value(format_args!(
                "motion lock bits {bits:#x}"
            )));
        }
        self.motion_locks = MotionLocks::from_bits(bits);
        self.user_data = r.u64()?;
        Ok(())
    }

    /// The stored and hashed type tag: static 0, dynamic 1, kinematic 2.
    pub(crate) fn type_tag_of(body_type: BodyType) -> u32 {
        match body_type {
            BodyType::Static => 0,
            BodyType::Dynamic => 1,
            BodyType::Kinematic => 2,
        }
    }

    pub fn save(&self, w: &mut DetWriter) {
        let Self {
            alive,
            body_type,
            set_index,
            local_index,
            island_id,
            island_index,
            head_contact_key,
            contact_count,
            sleep_threshold,
            sleep_time,
            enable_sleep,
            allow_fast_rotation,
            continuous,
            // Written by `Body::save_ccd_state` into the optional world CCD section.
            is_bullet: _,
            had_time_of_impact: _,
            gyroscopic,
            is_fast,
            // Written by the world's optional joint section so an ungrouped body keeps its bytes.
            collision_group: _,
            safety_factor: _,
            // Written by `Body::save_complete_state` into the optional world-complete section.
            motion_locks: _,
            // Written by `Body::save_event_state` and `Body::save_complete_state` into their optional sections.
            user_data: _,
            generation: _,
            // Index into the current step's move events; rebuilt every step.
            body_move_index: _,
            // Written by the world's optional dominance section when a live body is non-zero.
            dominance: _,
            // Written by `Body::save_mass_scale_state` into the optional mass-and-scale section.
            mass_override: _,
            scale: _,
            base_geometry: _,
            transform: Transform { p, q },
            center,
            center0,
            rotation0,
            local_center,
            force,
            torque,
            mass,
            inv_mass,
            inertia,
            inv_inertia_local,
            inv_inertia_world,
            min_extent,
            max_extent,
            linear_damping,
            angular_damping,
            gravity_scale,
            linear_velocity,
            angular_velocity,
            delta_position,
            delta_rotation,
            shape,
        } = self;
        w.bool(*alive);
        w.u32(Self::type_tag_of(*body_type));
        for v in [
            *set_index,
            *local_index,
            *island_id,
            *island_index,
            *head_contact_key,
            *contact_count,
        ] {
            w.i32(v);
        }
        w.f32(*sleep_threshold);
        w.f32(*sleep_time);
        for b in [
            *enable_sleep,
            *allow_fast_rotation,
            *continuous,
            *gyroscopic,
            *is_fast,
        ] {
            w.bool(b);
        }
        p.save(w);
        q.save(w);
        center.save(w);
        center0.save(w);
        rotation0.save(w);
        local_center.save(w);
        force.save(w);
        torque.save(w);
        w.f32(*mass);
        w.f32(*inv_mass);
        inertia.save(w);
        inv_inertia_local.save(w);
        inv_inertia_world.save(w);
        w.f32(*min_extent);
        max_extent.save(w);
        w.f32(*linear_damping);
        w.f32(*angular_damping);
        w.f32(*gravity_scale);
        linear_velocity.save(w);
        angular_velocity.save(w);
        delta_position.save(w);
        delta_rotation.save(w);
        shape.save(w);
    }

    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let alive = r.bool()?;
        let body_type = match r.u32()? {
            0 => BodyType::Static,
            1 => BodyType::Dynamic,
            2 => BodyType::Kinematic,
            k => return Err(DetStateError::bad_value(format_args!("body type {k}"))),
        };
        Ok(Self {
            alive,
            body_type,
            set_index: r.i32()?,
            local_index: r.i32()?,
            island_id: r.i32()?,
            island_index: r.i32()?,
            head_contact_key: r.i32()?,
            contact_count: r.i32()?,
            sleep_threshold: r.f32()?,
            sleep_time: r.f32()?,
            enable_sleep: r.bool()?,
            allow_fast_rotation: r.bool()?,
            continuous: r.bool()?,
            is_bullet: false,
            had_time_of_impact: false,
            gyroscopic: r.bool()?,
            is_fast: r.bool()?,
            safety_factor: DEFAULT_SAFETY_FACTOR,
            transform: Transform::new(Vec3::load(r)?, Quaternion::load(r)?),
            center: Vec3::load(r)?,
            center0: Vec3::load(r)?,
            rotation0: Quaternion::load(r)?,
            local_center: Vec3::load(r)?,
            force: Vec3::load(r)?,
            torque: Vec3::load(r)?,
            mass: r.f32()?,
            inv_mass: r.f32()?,
            inertia: Mat3::load(r)?,
            inv_inertia_local: Mat3::load(r)?,
            inv_inertia_world: Mat3::load(r)?,
            min_extent: r.f32()?,
            max_extent: Vec3::load(r)?,
            linear_damping: r.f32()?,
            angular_damping: r.f32()?,
            gravity_scale: r.f32()?,
            // Filled from the world's optional dominance section.
            dominance: 0,
            linear_velocity: Vec3::load(r)?,
            angular_velocity: Vec3::load(r)?,
            delta_position: Vec3::load(r)?,
            delta_rotation: Quaternion::load(r)?,
            // Filled from the world's optional joint section.
            collision_group: 0,
            // Filled from the world's optional world-complete section.
            motion_locks: MotionLocks::NONE,
            // Filled from the world's optional event section.
            user_data: 0,
            generation: 0,
            body_move_index: NULL,
            shape: BodyShape::load(r)?,
            // Implied from the main record after load, or filled from the mass-and-scale section.
            mass_override: None,
            scale: UNIT_SCALE,
            base_geometry: None,
        })
    }
}

impl StateHash for Body {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            alive,
            body_type,
            set_index,
            local_index,
            island_id,
            island_index,
            head_contact_key,
            contact_count,
            sleep_threshold,
            sleep_time,
            enable_sleep,
            allow_fast_rotation,
            continuous,
            // Continuous-collision fields are folded by `Body::hash_ccd_state`, which the world
            // hash reads only when a body differs from the pre-CCD default.
            is_bullet: _,
            had_time_of_impact: _,
            gyroscopic,
            is_fast,
            collision_group,
            safety_factor: _,
            // Folded by `Body::hash_complete_state` only when a body holds non-default values.
            motion_locks: _,
            // Folded by `Body::hash_event_metadata` and `Body::hash_complete_state` only when non-default.
            user_data: _,
            generation: _,
            // Index into the current step's move events; rebuilt every step.
            body_move_index: _,
            // Folded by the world's dominance section only when a live body is non-zero.
            dominance: _,
            // Folded by `Body::hash_mass_scale_state` only when the main record cannot imply it.
            mass_override: _,
            scale: _,
            base_geometry: _,
            transform,
            center,
            center0,
            rotation0,
            local_center,
            force,
            torque,
            mass,
            inv_mass,
            inertia,
            inv_inertia_local,
            inv_inertia_world,
            min_extent,
            max_extent,
            linear_damping,
            angular_damping,
            gravity_scale,
            linear_velocity,
            angular_velocity,
            delta_position,
            delta_rotation,
            shape,
        } = self;
        mix.u64(u64::from(*alive));
        mix.u64(u64::from(Self::type_tag_of(*body_type)));
        for v in [
            *set_index,
            *local_index,
            *island_id,
            *island_index,
            *head_contact_key,
            *contact_count,
        ] {
            mix.u64(i64::from(v) as u64);
        }
        mix.f32(*sleep_threshold);
        mix.f32(*sleep_time);
        for b in [
            *enable_sleep,
            *allow_fast_rotation,
            *continuous,
            *gyroscopic,
            *is_fast,
        ] {
            mix.u64(u64::from(b));
        }
        transform.hash_into(mix);
        center.hash_into(mix);
        center0.hash_into(mix);
        rotation0.hash_into(mix);
        local_center.hash_into(mix);
        force.hash_into(mix);
        torque.hash_into(mix);
        mix.f32(*mass);
        mix.f32(*inv_mass);
        inertia.hash_into(mix);
        inv_inertia_local.hash_into(mix);
        inv_inertia_world.hash_into(mix);
        mix.f32(*min_extent);
        max_extent.hash_into(mix);
        mix.f32(*linear_damping);
        mix.f32(*angular_damping);
        mix.f32(*gravity_scale);
        linear_velocity.hash_into(mix);
        angular_velocity.hash_into(mix);
        delta_position.hash_into(mix);
        delta_rotation.hash_into(mix);
        // Folded only when set, so an ungrouped body hashes as before collision groups existed.
        if *collision_group != 0 {
            mix.u64(i64::from(*collision_group) as u64);
        }
        shape.hash_into(mix);
    }
}

/// The scale of an unscaled body.
pub(crate) const UNIT_SCALE: Vec3 = Vec3::new(1.0, 1.0, 1.0);

/// Bitwise equality of two vectors, so `-0.0` and NaN payloads count as different.
pub(crate) fn vec_bits_eq(a: Vec3, b: Vec3) -> bool {
    a.x.to_bits() == b.x.to_bits() && a.y.to_bits() == b.y.to_bits() && a.z.to_bits() == b.z.to_bits()
}

/// Whether every scale component is finite and positive.
pub(crate) fn scale_is_valid(scale: Vec3) -> bool {
    scale.is_finite() && scale.x > 0.0 && scale.y > 0.0 && scale.z > 0.0
}

/// Mass data of a solid scaled by `scale` along its body axes.
///
/// With `k = sx * sy * sz` and `S = diag(sx, sy, sz)`: the mass becomes `k * mass` and the center
/// becomes `S * center`. The central inertia `I` is turned into the mass-weighted second moment
/// `C = tr(I) / 2 * E - I`, scaled as `C' = k * S * C * S` (each entry `C_ij` times
/// `k * s_i * s_j`), and turned back with `I' = tr(C') * E - C'`. A uniform scale `s` therefore
/// multiplies the inertia by `s^5`.
pub fn scale_mass_data(data: MassData, scale: Vec3) -> MassData {
    let k = scale.x * scale.y * scale.z;
    let s = [scale.x, scale.y, scale.z];
    let i = data.inertia;
    let cols = [i.cx, i.cy, i.cz];
    let half_trace = 0.5 * (i.cx.x + i.cy.y + i.cz.z);
    // C = tr(I)/2 E - I, then C'_ij = k s_i s_j C_ij; column j holds entries (0..3, j).
    let mut c = [[0.0_f32; 3]; 3];
    for (j, col) in cols.iter().enumerate() {
        for (row, value) in col.to_array().iter().enumerate() {
            let diagonal = if row == j { half_trace } else { 0.0 };
            c[j][row] = k * s[row] * s[j] * (diagonal - value);
        }
    }
    let trace = c[0][0] + c[1][1] + c[2][2];
    let column = |j: usize| {
        let e = |row: usize| if row == j { trace - c[j][row] } else { -c[j][row] };
        Vec3::new(e(0), e(1), e(2))
    };
    MassData {
        mass: k * data.mass,
        center: Vec3::new(
            data.center.x * scale.x,
            data.center.y * scale.y,
            data.center.z * scale.z,
        ),
        inertia: Mat3 {
            cx: column(0),
            cy: column(1),
            cz: column(2),
        },
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn body_record_stays_compact_for_20k_cache_residency() {
        let body_size = core::mem::size_of::<Body>();
        let shape_size = core::mem::size_of::<BodyShape>();
        assert!(
            body_size <= 640,
            "Body grew to {body_size} bytes (BodyShape={shape_size}); keep cold geometry boxed"
        );
    }
}

#[cfg(test)]
mod mass_data_limit_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::{World, WorldDef};

    #[test]
    fn set_body_mass_data_rejects_subnormal_mass() {
        let mut world = World::new(WorldDef::default());
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::ZERO,
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            ))
            .expect("valid body");
        let ok = world.set_body_mass_data(
            id,
            MassData {
                mass: f32::from_bits(1),
                center: Vec3::ZERO,
                inertia: Mat3::IDENTITY,
            },
        );
        assert!(!ok);
    }
}
