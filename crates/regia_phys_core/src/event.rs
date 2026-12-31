// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// include/box3d/types.h, src/contact.c, src/solver.c and src/physics_world.c, MIT licence.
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
//! Solver-world events: sensor enter/exit, contact touch begin/end/hit, body move events, and body
//! sleep and wake events.
//!
//! All events are plain data stored in per-kind buffers owned by [`crate::World`]. They stay valid
//! until the next [`crate::World::step`], and the buffers retain their capacity across steps so a
//! steady scene performs no heap allocations for event collection.
//!
//! Deterministic ordering (identical in [`crate::Mode::Strict`], [`crate::Mode::Fast`], and after
//! snapshot restore, regardless of creation order for the same ids):
//! - Sensor begin and end events: `(sensor_shape_id, visitor_shape_id)`.
//! - Contact begin, end, and hit events: `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b`.
//! - Body move events: `body_id`.
//! - Body sleep and wake events: `body_id`.
//!
//! [`TickEvents`] merges these with the hookable contact step's records and trigger volumes into
//! one stream per tick for the game's [`EventHook`].

use crate::hash::{Mix, StateHash};
use crate::linalg::{Transform, Vec3};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::BodyId;

/// A shape handle: slot index and generation.
///
/// While each body carries one shape, `index` equals its body's index. `generation` increments
/// when a body is destroyed so a reused slot never aliases a previously destroyed shape in sensor
/// or contact events. A slot whose generation reached `u16::MAX` is retired after destruction
/// instead of wrapping its generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShapeId {
    /// Zero-based slot index.
    pub index: u32,
    /// Generation counter for this slot.
    pub generation: u16,
}

impl ShapeId {
    /// Construct a shape handle from a slot index and generation.
    #[inline]
    pub const fn new(index: u32, generation: u16) -> Self {
        Self { index, generation }
    }

    /// Zero-based slot index as `usize`.
    #[inline]
    pub const fn slot_index(self) -> usize {
        self.index as usize
    }

    pub(crate) fn save(self, w: &mut DetWriter) {
        w.u32(self.index);
        w.u16(self.generation);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            index: r.u32()?,
            generation: r.u16()?,
        })
    }
}

impl StateHash for ShapeId {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64((u64::from(self.index) << 16) | u64::from(self.generation));
    }
}

/// A convex shape began overlapping a sensor shape during the step (`b3SensorBeginTouchEvent`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SensorBeginTouchEvent {
    /// The sensor shape's id.
    pub sensor_shape_id: ShapeId,
    /// The sensor shape's owning body id.
    pub sensor_body_id: BodyId,
    /// The sensor shape's user-data word (e.g. the game's entity id).
    pub sensor_user_data: u64,
    /// The visiting shape's id.
    pub visitor_shape_id: ShapeId,
    /// The visiting shape's owning body id.
    pub visitor_body_id: BodyId,
    /// The visiting shape's user-data word (e.g. the game's entity id).
    pub visitor_user_data: u64,
}

impl SensorBeginTouchEvent {
    /// Contract sort key: `(sensor_shape_id, visitor_shape_id)`.
    #[inline]
    pub const fn sort_key(&self) -> (ShapeId, ShapeId) {
        (self.sensor_shape_id, self.visitor_shape_id)
    }
}

impl StateHash for SensorBeginTouchEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.sensor_shape_id.hash_into(mix);
        self.sensor_body_id.hash_into(mix);
        mix.u64(self.sensor_user_data);
        self.visitor_shape_id.hash_into(mix);
        self.visitor_body_id.hash_into(mix);
        mix.u64(self.visitor_user_data);
    }
}

/// A shape stopped overlapping a sensor shape during the step (`b3SensorEndTouchEvent`).
///
/// Emitted when a visitor leaves the sensor, when either body is disabled or destroyed, or when
/// sensor events are disabled on either shape. Either shape or body id may refer to a destroyed
/// entity; check [`crate::World::is_shape_alive`] with the corresponding shape id before accessing
/// its body. Body ids alone are reusable slot indices and cannot detect a replacement body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SensorEndTouchEvent {
    /// The sensor shape's id.
    pub sensor_shape_id: ShapeId,
    /// The sensor shape's owning body id.
    pub sensor_body_id: BodyId,
    /// The sensor shape's user-data word (e.g. the game's entity id).
    pub sensor_user_data: u64,
    /// The visiting shape's id.
    pub visitor_shape_id: ShapeId,
    /// The visiting shape's owning body id.
    pub visitor_body_id: BodyId,
    /// The visiting shape's user-data word (e.g. the game's entity id).
    pub visitor_user_data: u64,
}

impl SensorEndTouchEvent {
    /// Contract sort key: `(sensor_shape_id, visitor_shape_id)`.
    #[inline]
    pub const fn sort_key(&self) -> (ShapeId, ShapeId) {
        (self.sensor_shape_id, self.visitor_shape_id)
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        self.sensor_shape_id.save(w);
        w.i32(self.sensor_body_id.raw());
        w.u64(self.sensor_user_data);
        self.visitor_shape_id.save(w);
        w.i32(self.visitor_body_id.raw());
        w.u64(self.visitor_user_data);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            sensor_shape_id: ShapeId::load(r)?,
            sensor_body_id: BodyId::from_raw(r.i32()?),
            sensor_user_data: r.u64()?,
            visitor_shape_id: ShapeId::load(r)?,
            visitor_body_id: BodyId::from_raw(r.i32()?),
            visitor_user_data: r.u64()?,
        })
    }
}

impl StateHash for SensorEndTouchEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.sensor_shape_id.hash_into(mix);
        self.sensor_body_id.hash_into(mix);
        mix.u64(self.sensor_user_data);
        self.visitor_shape_id.hash_into(mix);
        self.visitor_body_id.hash_into(mix);
        mix.u64(self.visitor_user_data);
    }
}

/// Sensor begin and end events collected during the last step (`b3SensorEvents`).
///
/// Both slices are sorted by `(sensor_shape_id, visitor_shape_id)` and remain valid until the next
/// [`crate::World::step`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SensorEvents<'a> {
    /// Shapes that entered a sensor this step.
    pub begin: &'a [SensorBeginTouchEvent],
    /// Shapes that exited a sensor this step (including destroyed or disabled shapes/sensors).
    pub end: &'a [SensorEndTouchEvent],
}

/// Two non-sensor shapes began touching (`b3ContactBeginTouchEvent`).
///
/// Always canonicalized so `shape_id_a <= shape_id_b`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContactBeginTouchEvent {
    /// The lower shape id of the pair.
    pub shape_id_a: ShapeId,
    /// Body id of `shape_id_a`.
    pub body_id_a: BodyId,
    /// User-data word of `shape_id_a`.
    pub user_data_a: u64,
    /// The higher shape id of the pair.
    pub shape_id_b: ShapeId,
    /// Body id of `shape_id_b`.
    pub body_id_b: BodyId,
    /// User-data word of `shape_id_b`.
    pub user_data_b: u64,
}

impl ContactBeginTouchEvent {
    /// Build a canonicalized begin event with `shape_id_a <= shape_id_b`.
    #[inline]
    pub fn canonical(
        shape_a: ShapeId,
        body_a: BodyId,
        user_a: u64,
        shape_b: ShapeId,
        body_b: BodyId,
        user_b: u64,
    ) -> Self {
        if shape_a <= shape_b {
            Self {
                shape_id_a: shape_a,
                body_id_a: body_a,
                user_data_a: user_a,
                shape_id_b: shape_b,
                body_id_b: body_b,
                user_data_b: user_b,
            }
        } else {
            Self {
                shape_id_a: shape_b,
                body_id_a: body_b,
                user_data_a: user_b,
                shape_id_b: shape_a,
                body_id_b: body_a,
                user_data_b: user_a,
            }
        }
    }

    /// Contract sort key: `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b`.
    #[inline]
    pub const fn sort_key(&self) -> (ShapeId, ShapeId) {
        (self.shape_id_a, self.shape_id_b)
    }
}

impl StateHash for ContactBeginTouchEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.shape_id_a.hash_into(mix);
        self.body_id_a.hash_into(mix);
        mix.u64(self.user_data_a);
        self.shape_id_b.hash_into(mix);
        self.body_id_b.hash_into(mix);
        mix.u64(self.user_data_b);
    }
}

/// Two non-sensor shapes stopped touching (`b3ContactEndTouchEvent`).
///
/// Always canonicalized so `shape_id_a <= shape_id_b`. Emitted when shapes separate or when either
/// body is disabled or destroyed while touching.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContactEndTouchEvent {
    /// The lower shape id of the pair.
    pub shape_id_a: ShapeId,
    /// Body id of `shape_id_a`.
    pub body_id_a: BodyId,
    /// User-data word of `shape_id_a`.
    pub user_data_a: u64,
    /// The higher shape id of the pair.
    pub shape_id_b: ShapeId,
    /// Body id of `shape_id_b`.
    pub body_id_b: BodyId,
    /// User-data word of `shape_id_b`.
    pub user_data_b: u64,
}

impl ContactEndTouchEvent {
    /// Build a canonicalized end event with `shape_id_a <= shape_id_b`.
    #[inline]
    pub fn canonical(
        shape_a: ShapeId,
        body_a: BodyId,
        user_a: u64,
        shape_b: ShapeId,
        body_b: BodyId,
        user_b: u64,
    ) -> Self {
        if shape_a <= shape_b {
            Self {
                shape_id_a: shape_a,
                body_id_a: body_a,
                user_data_a: user_a,
                shape_id_b: shape_b,
                body_id_b: body_b,
                user_data_b: user_b,
            }
        } else {
            Self {
                shape_id_a: shape_b,
                body_id_a: body_b,
                user_data_a: user_b,
                shape_id_b: shape_a,
                body_id_b: body_a,
                user_data_b: user_a,
            }
        }
    }

    /// Contract sort key: `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b`.
    #[inline]
    pub const fn sort_key(&self) -> (ShapeId, ShapeId) {
        (self.shape_id_a, self.shape_id_b)
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        self.shape_id_a.save(w);
        w.i32(self.body_id_a.raw());
        w.u64(self.user_data_a);
        self.shape_id_b.save(w);
        w.i32(self.body_id_b.raw());
        w.u64(self.user_data_b);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            shape_id_a: ShapeId::load(r)?,
            body_id_a: BodyId::from_raw(r.i32()?),
            user_data_a: r.u64()?,
            shape_id_b: ShapeId::load(r)?,
            body_id_b: BodyId::from_raw(r.i32()?),
            user_data_b: r.u64()?,
        })
    }
}

impl StateHash for ContactEndTouchEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.shape_id_a.hash_into(mix);
        self.body_id_a.hash_into(mix);
        mix.u64(self.user_data_a);
        self.shape_id_b.hash_into(mix);
        self.body_id_b.hash_into(mix);
        mix.u64(self.user_data_b);
    }
}

/// Two non-sensor shapes collided with an approach speed exceeding [`crate::WorldDef::hit_event_threshold`]
/// (`b3ContactHitEvent`).
///
/// Always canonicalized so `shape_id_a <= shape_id_b`; `normal` points from `shape_id_a` toward
/// `shape_id_b`. Only emitted for contacts that received a positive normal impulse during the step
/// (speculative contacts that never made impact are excluded).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactHitEvent {
    /// The lower shape id of the pair.
    pub shape_id_a: ShapeId,
    /// Body id of `shape_id_a`.
    pub body_id_a: BodyId,
    /// User-data word of `shape_id_a`.
    pub user_data_a: u64,
    /// The higher shape id of the pair.
    pub shape_id_b: ShapeId,
    /// Body id of `shape_id_b`.
    pub body_id_b: BodyId,
    /// User-data word of `shape_id_b`.
    pub user_data_b: u64,
    /// World-space contact midpoint at the start of the step.
    pub point: Vec3,
    /// Unit contact normal pointing from `shape_id_a` toward `shape_id_b`.
    pub normal: Vec3,
    /// Closing speed along the contact normal before the solve (m/s, strictly positive).
    pub approach_speed: f32,
}

impl ContactHitEvent {
    /// Build a canonicalized hit event with `shape_id_a <= shape_id_b`, flipping `normal` if A and
    /// B are swapped so `normal` always points from `shape_id_a` toward `shape_id_b`.
    #[expect(clippy::too_many_arguments, reason = "plain event constructor")]
    #[inline]
    pub fn canonical(
        shape_a: ShapeId,
        body_a: BodyId,
        user_a: u64,
        shape_b: ShapeId,
        body_b: BodyId,
        user_b: u64,
        point: Vec3,
        normal: Vec3,
        approach_speed: f32,
    ) -> Self {
        if shape_a <= shape_b {
            Self {
                shape_id_a: shape_a,
                body_id_a: body_a,
                user_data_a: user_a,
                shape_id_b: shape_b,
                body_id_b: body_b,
                user_data_b: user_b,
                point,
                normal,
                approach_speed,
            }
        } else {
            Self {
                shape_id_a: shape_b,
                body_id_a: body_b,
                user_data_a: user_b,
                shape_id_b: shape_a,
                body_id_b: body_a,
                user_data_b: user_a,
                point,
                normal: -normal,
                approach_speed,
            }
        }
    }

    /// Contract sort key: `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b`.
    #[inline]
    pub const fn sort_key(&self) -> (ShapeId, ShapeId) {
        (self.shape_id_a, self.shape_id_b)
    }
}

impl StateHash for ContactHitEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.shape_id_a.hash_into(mix);
        self.body_id_a.hash_into(mix);
        mix.u64(self.user_data_a);
        self.shape_id_b.hash_into(mix);
        self.body_id_b.hash_into(mix);
        mix.u64(self.user_data_b);
        self.point.hash_into(mix);
        self.normal.hash_into(mix);
        mix.f32(self.approach_speed);
    }
}

/// Contact begin, end, and hit events collected during the last step (`b3ContactEvents`).
///
/// Every slice is sorted by `(shape_id_a, shape_id_b)` with `shape_id_a <= shape_id_b` and remains
/// valid until the next [`crate::World::step`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ContactEvents<'a> {
    /// Pairs that began touching this step.
    pub begin: &'a [ContactBeginTouchEvent],
    /// Pairs that stopped touching this step (including destroyed or disabled bodies).
    pub end: &'a [ContactEndTouchEvent],
    /// Confirmed collisions whose closing speed exceeded [`crate::WorldDef::hit_event_threshold`].
    pub hit: &'a [ContactHitEvent],
}

/// A body updated by the solver during the last step (`b3BodyMoveEvent`).
///
/// Emitted for every awake dynamic or kinematic body stepped by the solver so a facade can sync
/// transforms from one contiguous slice. Static and already-sleeping bodies produce no move events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyMoveEvent {
    /// The body's id.
    pub body_id: BodyId,
    /// The body's shape id.
    pub shape_id: ShapeId,
    /// The body's user-data word (e.g. the game's entity id).
    pub user_data: u64,
    /// The body's world transform at the end of the step.
    pub transform: Transform,
    /// True if the body's island fell asleep at the end of this step.
    pub fell_asleep: bool,
}

impl BodyMoveEvent {
    pub(crate) const EMPTY: Self = Self {
        body_id: BodyId::from_index(0),
        shape_id: ShapeId::new(0, 0),
        user_data: 0,
        transform: Transform::IDENTITY,
        fell_asleep: false,
    };
}

impl StateHash for BodyMoveEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.body_id.hash_into(mix);
        self.shape_id.hash_into(mix);
        mix.u64(self.user_data);
        self.transform.hash_into(mix);
        mix.u64(u64::from(self.fell_asleep));
    }
}

/// Body move events collected during the last step (`b3BodyEvents`).
///
/// Sorted by `body_id` and valid until the next [`crate::World::step`].
#[derive(Clone, Copy, Debug, Default)]
pub struct BodyEvents<'a> {
    /// Awake bodies integrated during the last step (including bodies that fell asleep at its end).
    pub moved: &'a [BodyMoveEvent],
}

/// A body fell asleep or woke (see [`SleepEvents`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodySleepEvent {
    /// The body's id.
    pub body_id: BodyId,
    /// The body's shape id.
    pub shape_id: ShapeId,
    /// The body's user-data word (e.g. the game's entity id) when the event was recorded.
    pub user_data: u64,
}

impl BodySleepEvent {
    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.i32(self.body_id.raw());
        self.shape_id.save(w);
        w.u64(self.user_data);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            body_id: BodyId::from_raw(r.i32()?),
            shape_id: ShapeId::load(r)?,
            user_data: r.u64()?,
        })
    }
}

impl StateHash for BodySleepEvent {
    fn hash_into(&self, mix: &mut Mix) {
        self.body_id.hash_into(mix);
        self.shape_id.hash_into(mix);
        mix.u64(self.user_data);
    }
}

/// Bodies that fell asleep or woke, delivered with the last step.
///
/// `slept` lists every body of every island that fell asleep at the end of the step (the same bodies
/// whose [`BodyMoveEvent::fell_asleep`] is set). `woke` lists every body that left a sleeping set
/// for the awake set: during the step (a contact or joint touching an awake body) or between the
/// previous step and this one (`wake_body`, `set_transform`, impulses and forces with wake, removal
/// of a supporting body); wakes between steps are queued and delivered with the next step, like
/// contact end events. A body that was already awake produces nothing. Both slices are sorted by
/// `body_id` and valid until the next [`crate::World::step`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SleepEvents<'a> {
    /// Bodies whose island fell asleep at the end of the step.
    pub slept: &'a [BodySleepEvent],
    /// Bodies woken during the step or since the previous step.
    pub woke: &'a [BodySleepEvent],
}

/// Per-kind event buffers owned by [`crate::World`].
///
/// End-touch buffers are double-buffered (matching Box3D's `endEventArrayIndex`): end events caused
/// by world mutations between steps (`destroy_body`, `disable_body`) append to `end[end_index]`
/// without disturbing the previous step's readable slice `end[1 - end_index]`, and are delivered at
/// the end of the next step alongside any end events produced during that step.
#[derive(Clone, Debug, Default)]
pub(crate) struct EventBuffers {
    pub sensor_begin: Vec<SensorBeginTouchEvent>,
    pub sensor_end: [Vec<SensorEndTouchEvent>; 2],
    pub contact_begin: Vec<ContactBeginTouchEvent>,
    pub contact_end: [Vec<ContactEndTouchEvent>; 2],
    pub contact_hit: Vec<ContactHitEvent>,
    pub body_move: Vec<BodyMoveEvent>,
    /// Sleep events, double-buffered on `end_index` like the end events.
    pub body_sleep: [Vec<BodySleepEvent>; 2],
    /// Wake events, double-buffered on `end_index`: wakes between steps queue for the next step.
    pub body_wake: [Vec<BodySleepEvent>; 2],
    /// Index of the staging end-event buffer (0 or 1); readable buffer is `1 - end_index`.
    pub end_index: usize,
}

impl EventBuffers {
    /// Clear the per-step buffers at the start of a step while preserving their heap capacity.
    /// The staging end-event buffers are kept because they hold end events from pre-step mutations.
    pub fn begin_step(&mut self) {
        self.sensor_begin.clear();
        self.contact_begin.clear();
        self.contact_hit.clear();
        self.body_move.clear();
    }

    /// Push a contact end event into the current staging buffer.
    #[inline]
    pub fn push_contact_end(&mut self, event: ContactEndTouchEvent) {
        self.contact_end[self.end_index].push(event);
    }

    /// Sort all event buffers by their contract keys and swap the end-event double buffers.
    pub fn finish_step(&mut self) {
        let _span = tracing::trace_span!("phys_core.events").entered();
        let cur = self.end_index;
        self.sensor_begin
            .sort_unstable_by_key(SensorBeginTouchEvent::sort_key);
        self.sensor_end[cur].sort_unstable_by_key(SensorEndTouchEvent::sort_key);
        self.contact_begin
            .sort_unstable_by_key(ContactBeginTouchEvent::sort_key);
        self.contact_end[cur].sort_unstable_by_key(ContactEndTouchEvent::sort_key);
        self.contact_hit.sort_unstable_by_key(ContactHitEvent::sort_key);
        self.body_move.sort_unstable_by_key(|e| e.body_id);
        self.body_sleep[cur].sort_unstable_by_key(|e| e.body_id);
        self.body_wake[cur].sort_unstable_by_key(|e| e.body_id);

        self.end_index = 1 - cur;
        self.sensor_end[self.end_index].clear();
        self.contact_end[self.end_index].clear();
        self.body_sleep[self.end_index].clear();
        self.body_wake[self.end_index].clear();
    }

    /// Queue a sleep event for delivery with the current step.
    #[inline]
    pub fn push_sleep(&mut self, event: BodySleepEvent) {
        self.body_sleep[self.end_index].push(event);
    }

    /// Queue a wake event for delivery with the current or next step.
    #[inline]
    pub fn push_wake(&mut self, event: BodySleepEvent) {
        self.body_wake[self.end_index].push(event);
    }

    /// Drop queued sleep and wake events of `body_id` (the body is being destroyed or disabled).
    pub fn retract_sleep_events(&mut self, body_id: BodyId) {
        let cur = self.end_index;
        self.body_sleep[cur].retain(|e| e.body_id != body_id);
        self.body_wake[cur].retain(|e| e.body_id != body_id);
    }

    /// Sleep and wake events from the completed step.
    pub fn sleep_events(&self) -> SleepEvents<'_> {
        SleepEvents {
            slept: &self.body_sleep[1 - self.end_index],
            woke: &self.body_wake[1 - self.end_index],
        }
    }

    /// Whether sleep or wake events are queued for the next step.
    pub fn has_pending_sleep_events(&self) -> bool {
        !self.body_sleep[self.end_index].is_empty() || !self.body_wake[self.end_index].is_empty()
    }

    /// Hash the queued sleep and wake events in [`EventBuffers::save_pending_sleep`] order.
    pub fn hash_pending_sleep_into(&self, mix: &mut Mix) {
        for list in [&self.body_sleep[self.end_index], &self.body_wake[self.end_index]] {
            mix.u64(list.len() as u64);
            for e in list {
                e.hash_into(mix);
            }
        }
    }

    /// Save the queued sleep and wake events.
    pub fn save_pending_sleep(&self, w: &mut DetWriter) {
        w.seq(&self.body_sleep[self.end_index], |w, e| e.save(w));
        w.seq(&self.body_wake[self.end_index], |w, e| e.save(w));
    }

    /// Restore queued sleep and wake events into the staging buffers.
    pub fn load_pending_sleep(&mut self, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
        let cur = self.end_index;
        self.body_sleep[cur] = r.seq(BodySleepEvent::load)?;
        self.body_wake[cur] = r.seq(BodySleepEvent::load)?;
        Ok(())
    }

    /// Sensor events from the completed step.
    pub fn sensor_events(&self) -> SensorEvents<'_> {
        SensorEvents {
            begin: &self.sensor_begin,
            end: &self.sensor_end[1 - self.end_index],
        }
    }

    /// Contact events from the completed step.
    pub fn contact_events(&self) -> ContactEvents<'_> {
        ContactEvents {
            begin: &self.contact_begin,
            end: &self.contact_end[1 - self.end_index],
            hit: &self.contact_hit,
        }
    }

    /// Body move events from the completed step.
    pub fn body_events(&self) -> BodyEvents<'_> {
        BodyEvents {
            moved: &self.body_move,
        }
    }

    /// Whether any pending end events are queued for the next step.
    pub fn has_pending_end_events(&self) -> bool {
        !self.sensor_end[self.end_index].is_empty() || !self.contact_end[self.end_index].is_empty()
    }

    /// Hash pending end events queued for the next step (called only when non-empty).
    pub fn hash_pending_into(&self, mix: &mut Mix) {
        let se = &self.sensor_end[self.end_index];
        mix.u64(se.len() as u64);
        for e in se {
            e.hash_into(mix);
        }
        let ce = &self.contact_end[self.end_index];
        mix.u64(ce.len() as u64);
        for e in ce {
            e.hash_into(mix);
        }
    }

    /// Save pending end events queued for the next step.
    pub fn save_pending(&self, w: &mut DetWriter) {
        w.seq(&self.sensor_end[self.end_index], |w, e| e.save(w));
        w.seq(&self.contact_end[self.end_index], |w, e| e.save(w));
    }

    /// Restore pending end events into a fresh buffer set.
    pub fn load_pending(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let sensor_pending = r.seq(SensorEndTouchEvent::load)?;
        let contact_pending = r.seq(ContactEndTouchEvent::load)?;
        let mut buffers = Self::default();
        buffers.sensor_end[0] = sensor_pending;
        buffers.contact_end[0] = contact_pending;
        Ok(buffers)
    }
}

mod stream;

pub(crate) use stream::FrameEvents;
pub use stream::{
    EntityMap, EventHook, EventKind, EventSource, StreamParams, TickEvent, TickEventKey, TickEvents,
    TouchTracker, pack_entity, shape_entity, unpack_entity,
};
