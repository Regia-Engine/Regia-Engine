// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/sensor.c, src/sensor.h, src/sphere.c (`b3OverlapSphere`), src/capsule.c (`b3OverlapCapsule`),
// src/hull.c (`b3OverlapHull`) and src/shape.c (`b3MakeShapeProxy`), MIT licence.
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
//! Sensor shapes, per-step overlap tracking, and pipeline-side trigger volumes.
//!
//! # Solver-world sensors
//!
//! A sensor is a shape created with [`crate::ShapeDef::is_sensor`] set to `true`. Sensors never
//! generate contacts or collision impulses; instead, at the end of every [`crate::World::step`] each
//! enabled sensor queries overlapping convex shapes (spheres, capsules, hulls) that have
//! [`crate::ShapeDef::enable_sensor_events`] set to `true`, builds a sorted list of current
//! [`Visitor`]s, and diffs it against the previous step's list to emit
//! [`crate::event::SensorBeginTouchEvent`] and [`crate::event::SensorEndTouchEvent`].
//!
//! Overlap behavior and port boundaries:
//! - **Discrete occupancy**: sensors test overlap only at the end-of-step pose. A body moving faster
//!   than a sensor is thick can pass completely through in a single step without triggering begin or
//!   end events. The remedy is a thicker sensor volume or an explicit shape cast per tick. The pinned
//!   Box3D sensor task also appends swept hits to its overlap list; this discrete-only stage omits
//!   that path. Swept crossings belong to the continuous query surface (see ADR-14433).
//! - **Per-shape switch**: `enable_sensor_events` is `false` by default on both sensors and
//!   visitors; both shapes in a pair must enable it to produce overlap events.
//! - **Same body**: a sensor never reports another shape on the same body.
//! - **Sensor against sensor**: convex sensors with `enable_sensor_events` enabled on different
//!   bodies detect each other symmetrically (each reports the other as a visitor).
//! - **Static and sleeping bodies**: sensors may live on static, kinematic, or dynamic bodies, and
//!   still detect overlapping visitors even when the sensor's own body or the visitor's body is
//!   asleep. A sleeping visitor inside a sensor stays listed as inside and emits no spurious exit
//!   or duplicate enter. Two sleeping bodies never move, so their overlap state never changes and
//!   no events are emitted for them.
//! - **Destroy and disable**: destroying or disabling a visitor removes it from the next step's
//!   overlap list, emitting one end event; destroying a sensor immediately queues end events for
//!   every visitor currently inside it, delivered on the next step; disabling a sensor's body (or
//!   clearing `enable_sensor_events`) drops all current overlaps on the next step with one end event
//!   each.
//!
//! # Pipeline-side sensor volumes
//!
//! [`VolumeTracker`] provides the same enter, inside, and exit tracking for lightweight analytic
//! volumes ([`VolumeShape::Box`], [`VolumeShape::Sphere`], [`VolumeShape::BelowPlane`]) against
//! caller-supplied [`VolumeBody`] positions without creating solver bodies. All events and inside
//! queries are returned in ascending `(volume_id, body_id)` order, and [`VolumeTracker`] implements
//! [`crate::Snapshot`] and [`crate::StateHash`].

use crate::constants::{MAX_SHAPE_CAST_POINTS, OVERLAP_SLOP};
use crate::event::{SensorBeginTouchEvent, SensorEndTouchEvent, ShapeId};
use crate::float::det_clamp;
use crate::geom::shape::Shape;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::narrow::distance::{DistanceInput, ShapeProxy, SimplexCache, shape_distance};
use crate::narrow::vec_math::{inv_mul_transforms, transform_point};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::BodyId;

/// A shape currently overlapping a sensor (`b3Visitor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visitor {
    /// The visiting shape's id (slot index + generation).
    pub shape_id: ShapeId,
    /// The visiting shape's owning body id.
    pub body_id: BodyId,
    /// The visiting shape's user-data word captured while alive.
    pub user_data: u64,
}

impl Visitor {
    pub(crate) fn save(self, w: &mut DetWriter) {
        self.shape_id.save(w);
        w.i32(self.body_id.raw());
        w.u64(self.user_data);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            shape_id: ShapeId::load(r)?,
            body_id: BodyId::from_raw(r.i32()?),
            user_data: r.u64()?,
        })
    }
}

impl StateHash for Visitor {
    fn hash_into(&self, mix: &mut Mix) {
        self.shape_id.hash_into(mix);
        self.body_id.hash_into(mix);
        mix.u64(self.user_data);
    }
}

/// Persistent overlap state for one sensor shape (`b3Sensor`).
///
/// The sorted overlap list (`overlaps2`) decides the next step's begin and end events, so it is
/// part of saved world state ([`DetState`] and [`StateHash`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sensor {
    /// The sensor shape's id.
    pub sensor_shape_id: ShapeId,
    /// The sensor's owning body id.
    pub sensor_body_id: BodyId,
    /// The sensor shape's user-data word.
    pub sensor_user_data: u64,
    /// Previous step's overlaps, reused as a swap buffer (not saved state).
    pub(crate) overlaps1: Vec<Visitor>,
    /// Current step's overlaps, sorted ascending by `shape_id`.
    pub(crate) overlaps2: Vec<Visitor>,
}

impl Sensor {
    /// Create a sensor with no active overlaps.
    pub(crate) fn new(sensor_shape_id: ShapeId, sensor_body_id: BodyId, sensor_user_data: u64) -> Self {
        Self {
            sensor_shape_id,
            sensor_body_id,
            sensor_user_data,
            overlaps1: Vec::with_capacity(16),
            overlaps2: Vec::with_capacity(16),
        }
    }

    /// Visitors currently inside this sensor, in ascending `visitor.shape_id` order.
    pub fn overlaps(&self) -> &[Visitor] {
        &self.overlaps2
    }

    /// Swap the double buffers and clear the new active list, preserving capacity.
    pub(crate) fn begin_pass(&mut self) {
        core::mem::swap(&mut self.overlaps1, &mut self.overlaps2);
        self.overlaps2.clear();
    }

    /// Sort and deduplicate `overlaps2` by `(shape_id.index, shape_id.generation)`, then report
    /// whether the list changed compared to `overlaps1`.
    pub(crate) fn finish_pass(&mut self) -> bool {
        self.overlaps2.sort_unstable_by_key(|v| v.shape_id);
        self.overlaps2.dedup_by_key(|v| v.shape_id.index);
        self.overlaps1.len() != self.overlaps2.len()
            || self
                .overlaps1
                .iter()
                .zip(self.overlaps2.iter())
                .any(|(a, b)| a.shape_id != b.shape_id)
    }

    /// Emit begin and end events from the sorted difference of `overlaps1` (last step) and
    /// `overlaps2` (this step), porting `b3EndSensors` (`sensor.c:344-415`).
    pub(crate) fn emit_diff(
        &self,
        begin_out: &mut Vec<SensorBeginTouchEvent>,
        end_out: &mut Vec<SensorEndTouchEvent>,
    ) {
        let refs1 = &self.overlaps1;
        let refs2 = &self.overlaps2;
        let mut i1 = 0;
        let mut i2 = 0;

        while i1 < refs1.len() && i2 < refs2.len() {
            let r1 = refs1[i1];
            let r2 = refs2[i2];
            if r1.shape_id.index == r2.shape_id.index {
                if r1.shape_id.generation == r2.shape_id.generation {
                    // Persisted.
                    i1 += 1;
                    i2 += 1;
                } else {
                    // Slot reused by a new shape with a different generation: end old, begin new.
                    end_out.push(self.make_end_event(r1));
                    begin_out.push(self.make_begin_event(r2));
                    i1 += 1;
                    i2 += 1;
                }
            } else if r1.shape_id.index < r2.shape_id.index {
                end_out.push(self.make_end_event(r1));
                i1 += 1;
            } else {
                begin_out.push(self.make_begin_event(r2));
                i2 += 1;
            }
        }

        while i1 < refs1.len() {
            end_out.push(self.make_end_event(refs1[i1]));
            i1 += 1;
        }
        while i2 < refs2.len() {
            begin_out.push(self.make_begin_event(refs2[i2]));
            i2 += 1;
        }
    }

    /// Emit end events for every current visitor when this sensor is destroyed (`b3DestroySensor`).
    pub(crate) fn emit_destroy_ends(&self, end_out: &mut Vec<SensorEndTouchEvent>) {
        for &visitor in &self.overlaps2 {
            end_out.push(self.make_end_event(visitor));
        }
    }

    #[inline]
    fn make_begin_event(&self, visitor: Visitor) -> SensorBeginTouchEvent {
        SensorBeginTouchEvent {
            sensor_shape_id: self.sensor_shape_id,
            sensor_body_id: self.sensor_body_id,
            sensor_user_data: self.sensor_user_data,
            visitor_shape_id: visitor.shape_id,
            visitor_body_id: visitor.body_id,
            visitor_user_data: visitor.user_data,
        }
    }

    #[inline]
    fn make_end_event(&self, visitor: Visitor) -> SensorEndTouchEvent {
        SensorEndTouchEvent {
            sensor_shape_id: self.sensor_shape_id,
            sensor_body_id: self.sensor_body_id,
            sensor_user_data: self.sensor_user_data,
            visitor_shape_id: visitor.shape_id,
            visitor_body_id: visitor.body_id,
            visitor_user_data: visitor.user_data,
        }
    }
}

impl StateHash for Sensor {
    fn hash_into(&self, mix: &mut Mix) {
        self.sensor_shape_id.hash_into(mix);
        self.sensor_body_id.hash_into(mix);
        mix.u64(self.sensor_user_data);
        mix.u64(self.overlaps2.len() as u64);
        for v in &self.overlaps2 {
            v.hash_into(mix);
        }
    }
}

impl DetState for Sensor {
    const STATE_TAG: [u8; 8] = *b"phsensor";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.sensor_shape_id.save(w);
        w.i32(self.sensor_body_id.raw());
        w.u64(self.sensor_user_data);
        w.seq(&self.overlaps2, |w, v| v.save(w));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let sensor_shape_id = ShapeId::load(r)?;
        let sensor_body_id = BodyId::from_raw(r.i32()?);
        let sensor_user_data = r.u64()?;
        let overlaps2 = r.seq(Visitor::load)?;
        Ok(Self {
            sensor_shape_id,
            sensor_body_id,
            sensor_user_data,
            overlaps1: Vec::new(),
            overlaps2,
        })
    }
}

/// Whether `shape` is a convex shape that can act as a sensor visitor (`b3IsConvex`).
#[inline]
pub(crate) fn is_convex(shape: &Shape) -> bool {
    matches!(shape, Shape::Sphere(_) | Shape::Capsule(_) | Shape::Hull(_))
}

/// Build a GJK proxy for a convex shape (`b3MakeShapeProxy`).
fn shape_proxy_points<'a>(shape: &'a Shape, scratch: &'a mut [Vec3; 2]) -> Option<(&'a [Vec3], f32)> {
    match shape {
        Shape::Sphere(s) => {
            scratch[0] = s.center;
            Some((&scratch[..1], s.radius))
        }
        Shape::Capsule(c) => {
            scratch[0] = c.center1;
            scratch[1] = c.center2;
            Some((&scratch[..2], c.radius))
        }
        Shape::Hull(h) => Some((&h.points, 0.0)),
        // Half-spaces take a separate path in `overlap_shapes`; meshes, height fields and compounds
        // are not convex, so they have no single GJK proxy and never overlap as sensor or visitor.
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => None,
    }
}

/// Exact narrowphase overlap test between a sensor shape and a convex visitor shape
/// (`b3OverlapSensor`, `b3OverlapSphere`, `b3OverlapCapsule`, `b3OverlapHull`).
///
/// Transforms the visitor's proxy into the sensor's local frame and runs GJK distance; shapes
/// overlap when the distance is strictly below [`OVERLAP_SLOP`]. A half-space sensor overlaps a
/// convex visitor when any point of the visitor lies within `OVERLAP_SLOP` of the half-space.
pub fn overlap_shapes(
    sensor_shape: &Shape,
    sensor_xf: Transform,
    visitor_shape: &Shape,
    visitor_xf: Transform,
) -> bool {
    let mut visitor_scratch = [Vec3::ZERO; 2];
    let Some((visitor_points, visitor_radius)) = shape_proxy_points(visitor_shape, &mut visitor_scratch)
    else {
        return false;
    };

    let relative = inv_mul_transforms(sensor_xf, visitor_xf);
    let count = visitor_points.len().min(MAX_SHAPE_CAST_POINTS);
    let mut local_points = [Vec3::ZERO; MAX_SHAPE_CAST_POINTS];
    for (dst, &src) in local_points.iter_mut().zip(visitor_points.iter()).take(count) {
        *dst = transform_point(relative, src);
    }

    if let Shape::HalfSpace(plane) = sensor_shape {
        for &p in local_points.iter().take(count) {
            let signed = plane.normal.dot(p) - plane.offset - visitor_radius;
            if signed < OVERLAP_SLOP {
                return true;
            }
        }
        return false;
    }

    let mut sensor_scratch = [Vec3::ZERO; 2];
    let Some((sensor_points, sensor_radius)) = shape_proxy_points(sensor_shape, &mut sensor_scratch) else {
        return false;
    };

    let input = DistanceInput {
        proxy_a: ShapeProxy::new(sensor_points, sensor_radius),
        proxy_b: ShapeProxy::new(&local_points[..count], visitor_radius),
        transform: Transform::IDENTITY,
        use_radii: true,
    };
    let mut cache = SimplexCache::default();
    let output = shape_distance(&input, &mut cache, None);
    output.distance < OVERLAP_SLOP
}

// ----- Pipeline-side sensor volumes (without solver bodies) -----

/// An analytic trigger volume for pipeline-side queries without solver bodies.
///
/// Used by lockstep sims for kill planes, zone triggers, and area effects where creating rigid
/// bodies is unnecessary. All tests use only Strict `f32` arithmetic (`+ - * /`, comparisons,
/// [`det_clamp`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VolumeShape {
    /// An oriented box centered at `center` with positive `half_extents` and orientation `rotation`.
    Box {
        /// World-space box center.
        center: Vec3,
        /// Half-widths along the box's local axes.
        half_extents: Vec3,
        /// World-space orientation (unit quaternion).
        rotation: Quaternion,
    },
    /// A sphere centered at `center` with `radius`.
    Sphere {
        /// World-space sphere center.
        center: Vec3,
        /// Sphere radius.
        radius: f32,
    },
    /// The half-space `dot(normal, p) <= offset` (e.g. a kill plane below `y = offset` with
    /// `normal = Vec3::Y`).
    BelowPlane {
        /// Unit plane normal pointing out of the volume.
        normal: Vec3,
        /// Plane offset along `normal`.
        offset: f32,
    },
}

impl VolumeShape {
    /// An axis-aligned box centered at `center` with `half_extents`.
    #[inline]
    pub const fn box_at(center: Vec3, half_extents: Vec3) -> Self {
        Self::Box {
            center,
            half_extents,
            rotation: Quaternion::IDENTITY,
        }
    }

    /// An axis-aligned box spanning `min` to `max`.
    #[inline]
    pub fn aabb(min: Vec3, max: Vec3) -> Self {
        Self::Box {
            center: (min + max).scale(0.5),
            half_extents: (max - min).scale(0.5),
            rotation: Quaternion::IDENTITY,
        }
    }

    /// A sphere at `center` with `radius`.
    #[inline]
    pub const fn sphere(center: Vec3, radius: f32) -> Self {
        Self::Sphere { center, radius }
    }

    /// A half-space `dot(normal, p) <= offset`.
    #[inline]
    pub const fn below_plane(normal: Vec3, offset: f32) -> Self {
        Self::BelowPlane { normal, offset }
    }

    /// A horizontal kill plane containing every point with `y <= y_limit`.
    #[inline]
    pub const fn below_y(y_limit: f32) -> Self {
        Self::BelowPlane {
            normal: Vec3::Y,
            offset: y_limit,
        }
    }

    /// Whether a sphere at `position` with `radius` (zero for a point) overlaps this volume.
    pub fn overlaps_sphere(&self, position: Vec3, radius: f32) -> bool {
        let r = if radius > 0.0 { radius } else { 0.0 };
        match *self {
            Self::Box {
                center,
                half_extents,
                rotation,
            } => {
                let local = rotation.inv_rotate(position - center);
                let cx = det_clamp(local.x, -half_extents.x, half_extents.x);
                let cy = det_clamp(local.y, -half_extents.y, half_extents.y);
                let cz = det_clamp(local.z, -half_extents.z, half_extents.z);
                let dx = local.x - cx;
                let dy = local.y - cy;
                let dz = local.z - cz;
                dx * dx + dy * dy + dz * dz <= r * r
            }
            Self::Sphere {
                center,
                radius: vol_radius,
            } => {
                let d = position - center;
                let sum = vol_radius + r;
                d.dot(d) <= sum * sum
            }
            Self::BelowPlane { normal, offset } => normal.dot(position) - r <= offset,
        }
    }

    fn save(&self, w: &mut DetWriter) {
        match *self {
            Self::Box {
                center,
                half_extents,
                rotation,
            } => {
                w.u32(0);
                center.save(w);
                half_extents.save(w);
                rotation.save(w);
            }
            Self::Sphere { center, radius } => {
                w.u32(1);
                center.save(w);
                w.f32(radius);
            }
            Self::BelowPlane { normal, offset } => {
                w.u32(2);
                normal.save(w);
                w.f32(offset);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u32()? {
            0 => Ok(Self::Box {
                center: Vec3::load(r)?,
                half_extents: Vec3::load(r)?,
                rotation: Quaternion::load(r)?,
            }),
            1 => Ok(Self::Sphere {
                center: Vec3::load(r)?,
                radius: r.f32()?,
            }),
            2 => Ok(Self::BelowPlane {
                normal: Vec3::load(r)?,
                offset: r.f32()?,
            }),
            k => Err(DetStateError::bad_value(format_args!("volume shape {k}"))),
        }
    }
}

impl StateHash for VolumeShape {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::Box {
                center,
                half_extents,
                rotation,
            } => {
                mix.u64(0);
                center.hash_into(mix);
                half_extents.hash_into(mix);
                rotation.hash_into(mix);
            }
            Self::Sphere { center, radius } => {
                mix.u64(1);
                center.hash_into(mix);
                mix.f32(radius);
            }
            Self::BelowPlane { normal, offset } => {
                mix.u64(2);
                normal.hash_into(mix);
                mix.f32(offset);
            }
        }
    }
}

/// A lightweight body sample passed to [`VolumeTracker::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VolumeBody {
    /// The game's body or entity id.
    pub id: u64,
    /// World-space center position.
    pub position: Vec3,
    /// Bounding sphere radius (0.0 for a point test).
    pub radius: f32,
}

impl VolumeBody {
    /// A point body at `position`.
    #[inline]
    pub const fn point(id: u64, position: Vec3) -> Self {
        Self {
            id,
            position,
            radius: 0.0,
        }
    }

    /// A spherical body at `position` with `radius`.
    #[inline]
    pub const fn sphere(id: u64, position: Vec3, radius: f32) -> Self {
        Self { id, position, radius }
    }
}

/// An enter or exit transition for a pipeline-side sensor volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct VolumeEvent {
    /// The volume's id.
    pub volume_id: u64,
    /// The body's id.
    pub body_id: u64,
}

impl VolumeEvent {
    fn save(self, w: &mut DetWriter) {
        w.u64(self.volume_id);
        w.u64(self.body_id);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            volume_id: r.u64()?,
            body_id: r.u64()?,
        })
    }
}

impl StateHash for VolumeEvent {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.volume_id);
        mix.u64(self.body_id);
    }
}

/// Enter and exit events produced by the last [`VolumeTracker::step`].
///
/// Both slices are sorted by `(volume_id, body_id)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct VolumeEvents<'a> {
    /// Bodies that entered a volume on the last step.
    pub enter: &'a [VolumeEvent],
    /// Bodies that exited a volume on the last step (including removed bodies or volumes).
    pub exit: &'a [VolumeEvent],
}

#[derive(Clone, Debug, PartialEq)]
struct TrackedVolume {
    id: u64,
    shape: VolumeShape,
    enabled: bool,
    overlaps1: Vec<u64>,
    overlaps2: Vec<u64>,
}

impl TrackedVolume {
    fn save(&self, w: &mut DetWriter) {
        w.u64(self.id);
        self.shape.save(w);
        w.bool(self.enabled);
        w.seq(&self.overlaps2, |w, id| w.u64(*id));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            id: r.u64()?,
            shape: VolumeShape::load(r)?,
            enabled: r.bool()?,
            overlaps1: Vec::new(),
            overlaps2: r.seq(|r| r.u64())?,
        })
    }
}

impl StateHash for TrackedVolume {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.id);
        self.shape.hash_into(mix);
        mix.u64(u64::from(self.enabled));
        mix.u64(self.overlaps2.len() as u64);
        for &id in &self.overlaps2 {
            mix.u64(id);
        }
    }
}

/// Deterministic pipeline-side sensor volume tracker (no solver bodies required).
///
/// Tracks enter, inside, and exit transitions per `(volume_id, body_id)` in ascending id order.
/// Event and overlap buffers retain capacity across steps so a steady scene allocates nothing.
#[derive(Clone, Debug, Default)]
pub struct VolumeTracker {
    /// Volumes kept sorted by `id` (no hash containers).
    volumes: Vec<TrackedVolume>,
    enter_events: Vec<VolumeEvent>,
    exit_events: [Vec<VolumeEvent>; 2],
    end_index: usize,
}

impl VolumeTracker {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of registered volumes.
    pub fn volume_count(&self) -> usize {
        self.volumes.len()
    }

    /// Register a new enabled volume with `volume_id`. Returns `false` if `volume_id` already exists.
    pub fn add_volume(&mut self, volume_id: u64, shape: VolumeShape) -> bool {
        match self.volumes.binary_search_by_key(&volume_id, |v| v.id) {
            Ok(_) => false,
            Err(pos) => {
                self.volumes.insert(
                    pos,
                    TrackedVolume {
                        id: volume_id,
                        shape,
                        enabled: true,
                        overlaps1: Vec::new(),
                        overlaps2: Vec::new(),
                    },
                );
                true
            }
        }
    }

    /// Update the shape of an existing volume. Returns `false` if `volume_id` is not registered.
    pub fn set_volume(&mut self, volume_id: u64, shape: VolumeShape) -> bool {
        if let Ok(pos) = self.volumes.binary_search_by_key(&volume_id, |v| v.id) {
            self.volumes[pos].shape = shape;
            true
        } else {
            false
        }
    }

    /// Enable or disable an existing volume. A disabled volume drops all overlaps on the next step
    /// with one exit event each.
    pub fn set_volume_enabled(&mut self, volume_id: u64, enabled: bool) -> bool {
        if let Ok(pos) = self.volumes.binary_search_by_key(&volume_id, |v| v.id) {
            self.volumes[pos].enabled = enabled;
            true
        } else {
            false
        }
    }

    /// Remove a volume, queuing exit events for every body currently inside it (delivered after the
    /// next [`Self::step`]). Returns `false` if `volume_id` is not registered.
    pub fn remove_volume(&mut self, volume_id: u64) -> bool {
        if let Ok(pos) = self.volumes.binary_search_by_key(&volume_id, |v| v.id) {
            let removed = self.volumes.remove(pos);
            let pending = &mut self.exit_events[self.end_index];
            for body_id in removed.overlaps2 {
                pending.push(VolumeEvent { volume_id, body_id });
            }
            true
        } else {
            false
        }
    }

    /// Evaluate all volumes against `bodies` (any input order; results are sorted by id) and
    /// update the enter, inside, and exit buffers.
    pub fn step(&mut self, bodies: &[VolumeBody]) {
        let _span = tracing::trace_span!("phys_core.volume_sensors").entered();
        self.enter_events.clear();
        let cur = self.end_index;

        for vol in &mut self.volumes {
            core::mem::swap(&mut vol.overlaps1, &mut vol.overlaps2);
            vol.overlaps2.clear();

            if vol.enabled {
                for body in bodies {
                    if vol.shape.overlaps_sphere(body.position, body.radius) {
                        vol.overlaps2.push(body.id);
                    }
                }
                vol.overlaps2.sort_unstable();
                vol.overlaps2.dedup();
            }

            // Sorted diff between overlaps1 and overlaps2.
            let mut i1 = 0;
            let mut i2 = 0;
            while i1 < vol.overlaps1.len() && i2 < vol.overlaps2.len() {
                let b1 = vol.overlaps1[i1];
                let b2 = vol.overlaps2[i2];
                if b1 == b2 {
                    i1 += 1;
                    i2 += 1;
                } else if b1 < b2 {
                    self.exit_events[cur].push(VolumeEvent {
                        volume_id: vol.id,
                        body_id: b1,
                    });
                    i1 += 1;
                } else {
                    self.enter_events.push(VolumeEvent {
                        volume_id: vol.id,
                        body_id: b2,
                    });
                    i2 += 1;
                }
            }
            while i1 < vol.overlaps1.len() {
                self.exit_events[cur].push(VolumeEvent {
                    volume_id: vol.id,
                    body_id: vol.overlaps1[i1],
                });
                i1 += 1;
            }
            while i2 < vol.overlaps2.len() {
                self.enter_events.push(VolumeEvent {
                    volume_id: vol.id,
                    body_id: vol.overlaps2[i2],
                });
                i2 += 1;
            }
        }

        self.enter_events.sort_unstable();
        self.exit_events[cur].sort_unstable();
        self.end_index = 1 - cur;
        self.exit_events[self.end_index].clear();
    }

    /// Enter and exit events from the most recent [`Self::step`], sorted by `(volume_id, body_id)`.
    pub fn events(&self) -> VolumeEvents<'_> {
        VolumeEvents {
            enter: &self.enter_events,
            exit: &self.exit_events[1 - self.end_index],
        }
    }

    /// Body ids currently inside `volume_id`, in ascending `body_id` order.
    pub fn inside(&self, volume_id: u64) -> &[u64] {
        if let Ok(pos) = self.volumes.binary_search_by_key(&volume_id, |v| v.id) {
            &self.volumes[pos].overlaps2
        } else {
            &[]
        }
    }
}

impl StateHash for VolumeTracker {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.volumes.len() as u64);
        for vol in &self.volumes {
            vol.hash_into(mix);
        }
        let pending = &self.exit_events[self.end_index];
        mix.u64(pending.len() as u64);
        for e in pending {
            e.hash_into(mix);
        }
    }
}

impl DetState for VolumeTracker {
    const STATE_TAG: [u8; 8] = *b"phvoltrk";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.seq(&self.volumes, |w, v| v.save(w));
        w.seq(&self.exit_events[self.end_index], |w, e| e.save(w));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let volumes = r.seq(TrackedVolume::load)?;
        let pending = r.seq(VolumeEvent::load)?;
        let mut tracker = Self {
            volumes,
            enter_events: Vec::new(),
            exit_events: [pending, Vec::new()],
            end_index: 0,
        };
        // Ensure canonical sorted order even if loaded from raw streams.
        tracker.volumes.sort_unstable_by_key(|v| v.id);
        Ok(tracker)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{restore, snapshot};

    #[test]
    fn overlap_shapes_covers_every_sensor_and_visitor_combination() {
        let shapes = [
            Shape::sphere(Vec3::ZERO, 0.5),
            Shape::capsule(Vec3::new(0.0, -0.4, 0.0), Vec3::new(0.0, 0.4, 0.0), 0.3),
            Shape::cuboid(0.5, 0.5, 0.5),
        ];
        let origin = Transform::IDENTITY;
        let near = Transform::new(Vec3::new(0.4, 0.0, 0.0), Quaternion::IDENTITY);
        let far = Transform::new(Vec3::new(5.0, 0.0, 0.0), Quaternion::IDENTITY);

        for s in &shapes {
            for v in &shapes {
                assert!(overlap_shapes(s, origin, v, near));
                assert!(!overlap_shapes(s, origin, v, far));
            }
        }
        // Half-space sensor detects convex visitors below its plane, rejects half-space visitors.
        let plane = Shape::half_space(Vec3::Y, 0.0);
        for v in &shapes {
            assert!(overlap_shapes(
                &plane,
                origin,
                v,
                Transform::new(Vec3::new(0.0, -0.1, 0.0), Quaternion::IDENTITY)
            ));
            assert!(!overlap_shapes(
                &plane,
                origin,
                v,
                Transform::new(Vec3::new(0.0, 3.0, 0.0), Quaternion::IDENTITY)
            ));
        }
        assert!(!overlap_shapes(&plane, origin, &plane, origin));
    }

    #[test]
    fn sensor_det_state_round_trip_and_hash() {
        let mut s = Sensor::new(ShapeId::new(3, 1), BodyId::from_index(3), 999);
        s.overlaps2.push(Visitor {
            shape_id: ShapeId::new(7, 0),
            body_id: BodyId::from_index(7),
            user_data: 42,
        });
        let bytes = snapshot(&s, 12).expect("sensor snapshot");
        let (tick, back): (u64, Sensor) = restore(&bytes).expect("sensor restore");
        assert_eq!(tick, 12);
        assert_eq!(back.overlaps(), s.overlaps());
        assert_eq!(back.state_hash(), s.state_hash());
    }
}
