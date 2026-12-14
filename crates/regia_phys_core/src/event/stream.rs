// SPDX-License-Identifier: MPL-2.0
//! One event stream per tick over every contact pipeline.
//!
//! The crate has two contact pipelines: the solver world ([`crate::World`], which writes the
//! per-kind buffers of [`crate::event`]) and the hookable contact step
//! ([`crate::collide::step::step_contacts`], which writes [`ContactRecord`]s and, through
//! [`crate::sensor::VolumeTracker`], trigger-volume events). A game that runs both, or a disc
//! response that reports its own impacts, wants one list it can walk to decide damage. A
//! [`TickEvents`] is that list: every producer pushes into it, [`TickEvents::finish`] sorts it, and
//! [`TickEvents::dispatch`] hands each event to the game's [`EventHook`]. Damage rules stay in the
//! game; the stream only reports what touched, how fast and how hard.
//!
//! # Order
//!
//! A finished stream is sorted by [`TickEvent::sort_key`]:
//! `(kind, lower entity, higher entity, feature, source)`, then by the record's float bits, then by
//! `(record.a, record.b)` (which separates a sensor event from its sensor/visitor mirror). Two
//! events compare equal only when every field matches, so the order depends only on what was
//! pushed, never on push order. A producer that
//! splits its work over worker threads, or a host that pushes the pipelines in another order, gets
//! the same stream, and so does [`crate::Mode::Strict`] against [`crate::Mode::Fast`] whenever the
//! two modes produce the same set of events.
//!
//! Every event carries the step that produced it ([`TickEvent::step`]): the stream's tick, which for
//! the solver world is [`crate::World::step_count`] after the step (the first step is 1). The sort
//! compares the step first, so a list that holds several ticks (the frame list of
//! [`crate::World::set_frame_events`]) reads in step order, each step in the order above.
//!
//! # Frames
//!
//! A host that runs several fixed steps per rendered frame wants every event of the frame, in the
//! order the steps produced them. [`crate::World::set_frame_events`] turns on a list that each
//! [`crate::World::step`] appends to: the step's events in stream order, stamped with the step.
//! A pair may appear more than once (begin, end and begin again over three steps); nothing is merged
//! or dropped. The host reads [`crate::World::frame_events`] once per frame and empties the list with
//! [`crate::World::clear_frame_events`]; the list keeps its capacity, so a warm scene does not
//! allocate.
//!
//! # Records
//!
//! Every event carries a [`ContactRecord`]. For contact kinds ([`EventKind::BeginTouch`],
//! [`EventKind::EndTouch`], [`EventKind::Hit`], [`EventKind::ControllerContact`]) `record.a` is the
//! lower entity and `record.normal` points from `record.a` to `record.b`. For sensor kinds
//! `record.a` is the sensor and `record.b` the visitor, whichever id is lower. For
//! [`EventKind::Sleep`] and [`EventKind::Wake`] both `record.a` and `record.b` are the body. Fields a
//! kind has no value for are zero; [`EventKind`] lists them.
//!
//! Solver-world points: a begin touch places the deepest manifold point at the bodies' centers
//! after the step (the world keeps no start-of-step center once the step ends), while a hit keeps
//! [`crate::event::ContactHitEvent::point`], placed at the centers the step started from. For a
//! pair that begins touching and hits in the same step the two points differ by the step's
//! motion of the pair's midpoint; use the hit's point where the impact position matters.
//!
//! # Closing speed
//!
//! `record.closing_speed` is the approach speed along the normal *before* the solve of the step the
//! event is reported in, never negative:
//! - Solver world: the largest `-normal_velocity` over the manifold's points, where the solver
//!   samples `normal_velocity = n · ((v_b + w_b × r_b) - (v_a + w_a × r_a))` in its prepare stage
//!   from the body velocities at the start of the step (after the previous step's integration,
//!   before this step's gravity and impulses). The solver samples it only for pairs where either
//!   shape has hit events enabled ([`crate::ShapeDef::enable_hit_events`]); other solver-world pairs
//!   report `0`. Hit events report the same number as [`crate::event::ContactHitEvent::approach_speed`].
//! - Hookable contact step: `max((v_a - v_b) · n_ab, 0)` from the velocities the bodies had when
//!   [`crate::collide::step::step_contacts`] started, as written in [`ContactRecord::closing_speed`].
//! - Producers outside this crate document their own velocities (the disc response reports the
//!   speed before its impulse).
//!
//! `record.normal_impulse` is the normal impulse the step applied to the pair, summed over the
//! step (solver world: the sum of every point's `total_normal_impulse`).
//!
//! # Saved state
//!
//! A [`TickEvents`] is output, rebuilt every tick and never saved. The state that decides the next
//! tick's events is saved by its owner: the solver world saves its contact touching flags, sensor
//! overlap lists and the end events queued between steps (so a restored world delivers the same
//! queued end events on its next step; the last completed step's readable buffers are not saved and
//! are empty after a restore); the hookable step's touch state is a [`TouchTracker`], which is a
//! [`crate::state::DetState`]; trigger volumes save in [`crate::sensor::VolumeTracker`]. Restore all
//! of them from the same tick and the next tick's stream is the original's, bit for bit.

use crate::arena::EntityId;
use crate::collide::response::ContactRecord;
use crate::float::det_max;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::sensor::VolumeEvents;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyId, World};

use super::ShapeId;

/// What happened. The declaration order is the stream's first sort key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum EventKind {
    /// A pair began touching. The record holds the contact as it began (closing speed, the step's
    /// normal impulse, deepest point and penetration).
    BeginTouch = 0,
    /// A pair stopped touching. Only `a` and `b` are set; every other field is zero.
    EndTouch = 1,
    /// A pair hit: its closing speed exceeded the producer's threshold. The solver world and the
    /// hookable contact step also require a positive normal impulse; the disc source reports every
    /// ram past its threshold, with `normal_impulse` `0` when neither body can move.
    Hit = 2,
    /// A visitor entered a sensor or trigger volume. Only `a` (sensor) and `b` (visitor) are set.
    SensorBegin = 3,
    /// A visitor left a sensor or trigger volume. Only `a` (sensor) and `b` (visitor) are set.
    SensorEnd = 4,
    /// A joint's constraint impulse over the step passed its threshold. `normal_impulse` holds the
    /// impulse; `feature` names the joint.
    JointThreshold = 5,
    /// A character controller touched something. The record holds the contact at first touch.
    ControllerContact = 6,
    /// A body's island fell asleep. `a` and `b` are both the body; every other field is zero.
    Sleep = 7,
    /// A sleeping body woke. `a` and `b` are both the body; every other field is zero.
    Wake = 8,
}

impl EventKind {
    /// Every kind, in stream order.
    pub const ALL: [EventKind; 9] = [
        EventKind::BeginTouch,
        EventKind::EndTouch,
        EventKind::Hit,
        EventKind::SensorBegin,
        EventKind::SensorEnd,
        EventKind::JointThreshold,
        EventKind::ControllerContact,
        EventKind::Sleep,
        EventKind::Wake,
    ];

    /// The kind's stable name (`"begin_touch"`, `"hit"`, ...), used by the agent surface and logs.
    pub const fn name(self) -> &'static str {
        match self {
            EventKind::BeginTouch => "begin_touch",
            EventKind::EndTouch => "end_touch",
            EventKind::Hit => "hit",
            EventKind::SensorBegin => "sensor_begin",
            EventKind::SensorEnd => "sensor_end",
            EventKind::JointThreshold => "joint_threshold",
            EventKind::ControllerContact => "controller_contact",
            EventKind::Sleep => "sleep",
            EventKind::Wake => "wake",
        }
    }
}

/// Which pipeline wrote an event. The last component of the sort key, so the same pair reported by
/// two pipelines keeps a fixed order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum EventSource {
    /// The solver world ([`crate::World`]).
    World = 0,
    /// The hookable contact step and its trigger volumes.
    Collide = 1,
    /// A disc push response outside this crate.
    Disc = 2,
    /// Anything else the host pushes itself (joints, controllers, game-side contacts).
    Host = 3,
}

/// One event of a tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TickEvent {
    /// What happened.
    pub kind: EventKind,
    /// Which pipeline reported it.
    pub source: EventSource,
    /// The shape or feature id inside the pair: for the solver world the two shape slot indices
    /// (`a`'s in the high 32 bits), for a joint the joint id, otherwise what the producer passed
    /// (`0` when a pair has one feature).
    pub feature: u64,
    /// The pair and its contact numbers.
    pub record: ContactRecord,
    /// The step that produced the event: the tick passed to [`TickEvents::begin_tick`], which for
    /// the solver world is [`crate::World::step_count`] after the step (the first step is 1). Not
    /// part of [`StateHash`] for the event: [`TickEvents`] hashes its tick once.
    pub step: u64,
}

/// Sort key of a [`TickEvent`]: `(kind, lower entity, higher entity, feature, source)`.
pub type TickEventKey = (EventKind, EntityId, EntityId, u64, EventSource);

impl TickEvent {
    /// The lower of the two entity ids.
    #[inline]
    pub fn lower(&self) -> EntityId {
        self.record.a.min(self.record.b)
    }

    /// The higher of the two entity ids.
    #[inline]
    pub fn higher(&self) -> EntityId {
        self.record.a.max(self.record.b)
    }

    /// The stream's sort key.
    #[inline]
    pub fn sort_key(&self) -> TickEventKey {
        (self.kind, self.lower(), self.higher(), self.feature, self.source)
    }

    /// The record's float fields as bits: the first tie-break after [`TickEvent::sort_key`].
    fn record_bits(&self) -> [u32; 9] {
        let r = &self.record;
        [
            r.normal.x.to_bits(),
            r.normal.y.to_bits(),
            r.normal.z.to_bits(),
            r.point.x.to_bits(),
            r.point.y.to_bits(),
            r.point.z.to_bits(),
            r.penetration.to_bits(),
            r.closing_speed.to_bits(),
            r.normal_impulse.to_bits(),
        ]
    }
}

fn hash_entity(id: EntityId, mix: &mut Mix) {
    mix.u64(u64::from(id.index));
    mix.u64(u64::from(id.generation));
}

impl StateHash for TickEvent {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.kind as u64);
        mix.u64(self.source as u64);
        mix.u64(self.feature);
        let r = &self.record;
        hash_entity(r.a, mix);
        hash_entity(r.b, mix);
        r.normal.hash_into(mix);
        r.point.hash_into(mix);
        mix.f32(r.penetration);
        mix.f32(r.closing_speed);
        mix.f32(r.normal_impulse);
    }
}

/// An entity id packed in a `u64`: `index` in the low 32 bits, `generation` in the high 32.
#[inline]
pub const fn pack_entity(id: EntityId) -> u64 {
    (id.index as u64) | ((id.generation as u64) << 32)
}

/// The inverse of [`pack_entity`]: the default mapping for producers that name bodies by a `u64`
/// (trigger volumes, the solver world's user-data words).
#[inline]
pub const fn unpack_entity(word: u64) -> EntityId {
    EntityId {
        index: word as u32,
        generation: (word >> 32) as u32,
    }
}

/// The default solver-world mapping: the shape's slot index and generation as the entity id.
#[inline]
pub fn shape_entity(shape: ShapeId, _body: BodyId, _user_data: u64) -> EntityId {
    EntityId {
        index: shape.index,
        generation: u32::from(shape.generation),
    }
}

/// A record with only the pair set.
fn bare_record(a: EntityId, b: EntityId) -> ContactRecord {
    ContactRecord {
        a,
        b,
        normal: Vec3::ZERO,
        point: Vec3::ZERO,
        penetration: 0.0,
        closing_speed: 0.0,
        normal_impulse: 0.0,
    }
}

/// `record` with `a <= b`, flipping the normal when the pair is swapped.
fn canonical(mut record: ContactRecord) -> ContactRecord {
    if record.b < record.a {
        std::mem::swap(&mut record.a, &mut record.b);
        record.normal = -record.normal;
    }
    record
}

/// Settings of the stream's own producers (the hookable step and trigger volumes). The solver
/// world keeps its own threshold in [`crate::WorldDef::hit_event_threshold`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StreamParams {
    /// Closing speed above which a hookable-step contact with a positive normal impulse is a
    /// [`EventKind::Hit`] (m/s). Default `1.0`, the solver world's default.
    pub hit_threshold: f32,
}

impl Default for StreamParams {
    fn default() -> Self {
        Self { hit_threshold: 1.0 }
    }
}

impl StateHash for StreamParams {
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(self.hit_threshold);
    }
}

impl DetState for StreamParams {
    const STATE_TAG: [u8; 8] = *b"RGEVTPRM";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.hit_threshold);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            hit_threshold: r.f32()?,
        })
    }
}

/// The game's side of the stream: called once per event, in stream order.
///
/// The hook decides what an event means (fall damage from a hit's closing speed, ram damage from
/// a pair's closing speed and impulse, a pickup from a sensor begin). Any `FnMut(u64, &TickEvent)`
/// is a hook.
pub trait EventHook {
    /// One event of tick `tick`.
    fn on_event(&mut self, tick: u64, event: &TickEvent);
}

impl<F: FnMut(u64, &TickEvent)> EventHook for F {
    fn on_event(&mut self, tick: u64, event: &TickEvent) {
        self(tick, event);
    }
}

/// The events of one tick from every pipeline, in one deterministic order.
///
/// Call [`TickEvents::begin_tick`], push from each pipeline after it stepped, then
/// [`TickEvents::finish`]; read with [`TickEvents::events`] or [`TickEvents::dispatch`]. The buffer
/// keeps its capacity across ticks, so a steady scene does not allocate.
#[derive(Clone, Debug, Default)]
pub struct TickEvents {
    tick: u64,
    events: Vec<TickEvent>,
    finished: bool,
}

impl TickEvents {
    /// An empty stream for tick 0.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear the stream for tick `tick`, keeping the buffer.
    pub fn begin_tick(&mut self, tick: u64) {
        self.tick = tick;
        self.events.clear();
        self.finished = false;
    }

    /// The tick the stream holds.
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Whether [`TickEvents::finish`] ran since the last push.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Number of events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether the stream is empty.
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Push one event exactly as given.
    pub fn push(&mut self, event: TickEvent) {
        self.events.push(event);
        self.finished = false;
    }

    /// Push one event for a pair in either order. For every kind but the sensor kinds the stream
    /// puts the lower id in `record.a` and flips the normal to match; sensor kinds keep the sensor
    /// in `record.a`.
    pub fn push_pair(&mut self, kind: EventKind, source: EventSource, feature: u64, record: ContactRecord) {
        let record = match kind {
            EventKind::SensorBegin | EventKind::SensorEnd => record,
            _ => canonical(record),
        };
        self.push_record(kind, source, feature, record);
    }

    fn push_record(&mut self, kind: EventKind, source: EventSource, feature: u64, record: ContactRecord) {
        self.push(TickEvent {
            kind,
            source,
            feature,
            record,
            step: self.tick,
        });
    }

    /// Push a joint threshold event between `a` and `b` for joint `joint` with the step's
    /// constraint impulse `impulse`.
    pub fn push_joint_threshold(&mut self, a: EntityId, b: EntityId, joint: u64, impulse: f32) {
        let mut record = bare_record(a.min(b), a.max(b));
        record.normal_impulse = impulse;
        self.push_record(EventKind::JointThreshold, EventSource::Host, joint, record);
    }

    /// Push a controller contact: `record` is the contact at first touch (`a` and `b` in any order;
    /// the stream puts the lower id first and flips the normal to match).
    pub fn push_controller_contact(&mut self, record: ContactRecord, feature: u64) {
        self.push_record(
            EventKind::ControllerContact,
            EventSource::Host,
            feature,
            canonical(record),
        );
    }

    /// Push the solver world's events of its last step: contact begin, end and hit, and sensor
    /// begin and end. `entity` maps a shape (with its body and user-data word) to the stream's
    /// entity id; [`shape_entity`] uses the shape id itself.
    ///
    /// Call it after [`crate::World::step`] and before the next mutation that queues end events.
    pub fn push_world(&mut self, world: &World, mut entity: impl FnMut(ShapeId, BodyId, u64) -> EntityId) {
        let _span = tracing::trace_span!("phys_core.events.world").entered();
        let contacts = world.contact_events();
        for e in contacts.begin {
            let a = entity(e.shape_id_a, e.body_id_a, e.user_data_a);
            let b = entity(e.shape_id_b, e.body_id_b, e.user_data_b);
            let record = world_record(world, e.body_id_a, e.body_id_b, a, b, None);
            self.push_record(
                EventKind::BeginTouch,
                EventSource::World,
                shape_feature(e.shape_id_a, e.shape_id_b, record.a == a),
                record,
            );
        }
        for e in contacts.end {
            let a = entity(e.shape_id_a, e.body_id_a, e.user_data_a);
            let b = entity(e.shape_id_b, e.body_id_b, e.user_data_b);
            let record = bare_record(a.min(b), a.max(b));
            self.push_record(
                EventKind::EndTouch,
                EventSource::World,
                shape_feature(e.shape_id_a, e.shape_id_b, a <= b),
                record,
            );
        }
        for e in contacts.hit {
            let a = entity(e.shape_id_a, e.body_id_a, e.user_data_a);
            let b = entity(e.shape_id_b, e.body_id_b, e.user_data_b);
            let mut record = world_record(world, e.body_id_a, e.body_id_b, a, b, Some(e.normal));
            record.point = e.point;
            record.closing_speed = e.approach_speed;
            self.push_record(
                EventKind::Hit,
                EventSource::World,
                shape_feature(e.shape_id_a, e.shape_id_b, record.a == a),
                record,
            );
        }
        let sensors = world.sensor_events();
        for e in sensors.begin {
            let s = entity(e.sensor_shape_id, e.sensor_body_id, e.sensor_user_data);
            let v = entity(e.visitor_shape_id, e.visitor_body_id, e.visitor_user_data);
            self.push_record(
                EventKind::SensorBegin,
                EventSource::World,
                shape_feature(e.sensor_shape_id, e.visitor_shape_id, true),
                bare_record(s, v),
            );
        }
        for e in sensors.end {
            let s = entity(e.sensor_shape_id, e.sensor_body_id, e.sensor_user_data);
            let v = entity(e.visitor_shape_id, e.visitor_body_id, e.visitor_user_data);
            self.push_record(
                EventKind::SensorEnd,
                EventSource::World,
                shape_feature(e.sensor_shape_id, e.visitor_shape_id, true),
                bare_record(s, v),
            );
        }
    }

    /// Push the solver world's sleep and wake events of its last step ([`World::sleep_events`]):
    /// one [`EventKind::Sleep`] or [`EventKind::Wake`] per body, with `record.a == record.b` the
    /// body's entity and `feature` 0. `entity` maps a body (with its shape and user-data word) to the
    /// stream's entity id, as in [`TickEvents::push_world`].
    ///
    /// Kept apart from [`TickEvents::push_world`] so hosts that do not consume sleep state keep their
    /// stream unchanged.
    pub fn push_world_sleep(
        &mut self,
        world: &World,
        mut entity: impl FnMut(ShapeId, BodyId, u64) -> EntityId,
    ) {
        let _span = tracing::trace_span!("phys_core.events.world_sleep").entered();
        let events = world.sleep_events();
        for (kind, list) in [(EventKind::Sleep, events.slept), (EventKind::Wake, events.woke)] {
            for e in list {
                let id = entity(e.shape_id, e.body_id, e.user_data);
                self.push_record(kind, EventSource::World, 0, bare_record(id, id));
            }
        }
    }

    /// Push the hookable contact step's records of this tick: begin and end touch from `touch`
    /// (updated here), and a hit for every record whose closing speed exceeds
    /// [`StreamParams::hit_threshold`] with a positive normal impulse. `records` is
    /// [`crate::collide::step::ContactScratch::records`] of the step just run.
    pub fn push_collide(
        &mut self,
        records: &[ContactRecord],
        touch: &mut TouchTracker,
        params: &StreamParams,
    ) {
        let _span = tracing::trace_span!("phys_core.events.collide", records = records.len()).entered();
        touch.update(records, self);
        for r in records {
            if r.closing_speed > params.hit_threshold && r.normal_impulse > 0.0 {
                self.push_record(EventKind::Hit, EventSource::Collide, 0, canonical(*r));
            }
        }
    }

    /// Push trigger-volume enter and exit events of the hookable pipeline. `entity` maps the
    /// volume's and body's `u64` ids to stream entities; [`unpack_entity`] reverses
    /// [`pack_entity`].
    pub fn push_volumes(&mut self, events: VolumeEvents<'_>, mut entity: impl FnMut(u64) -> EntityId) {
        for e in events.enter {
            let record = bare_record(entity(e.volume_id), entity(e.body_id));
            self.push_record(EventKind::SensorBegin, EventSource::Collide, 0, record);
        }
        for e in events.exit {
            let record = bare_record(entity(e.volume_id), entity(e.body_id));
            self.push_record(EventKind::SensorEnd, EventSource::Collide, 0, record);
        }
    }

    /// Sort the stream into its contract order. Idempotent.
    pub fn finish(&mut self) {
        if self.finished {
            return;
        }
        let _span = tracing::trace_span!("phys_core.events.finish", events = self.events.len()).entered();
        // The step first keeps a multi-step list in step order (a single tick's events share one
        // step). The key orders the pair as a set; `(a, b)` last separates a sensor/visitor swap (or
        // a raw push with `a > b`) from its mirror, so equal comparisons only happen between
        // identical events and the unstable sort cannot expose push order.
        self.events.sort_unstable_by(|x, y| {
            x.step
                .cmp(&y.step)
                .then_with(|| x.sort_key().cmp(&y.sort_key()))
                .then_with(|| x.record_bits().cmp(&y.record_bits()))
                .then_with(|| (x.record.a, x.record.b).cmp(&(y.record.a, y.record.b)))
        });
        self.finished = true;
    }

    /// The events. In contract order once [`TickEvents::finish`] ran; in push order before.
    pub fn events(&self) -> &[TickEvent] {
        &self.events
    }

    /// The events of one kind, in stream order.
    pub fn of_kind(&self, kind: EventKind) -> impl Iterator<Item = &TickEvent> + '_ {
        self.events.iter().filter(move |e| e.kind == kind)
    }

    /// Sort if needed, then hand every event to `hook` in stream order.
    pub fn dispatch<H: EventHook + ?Sized>(&mut self, hook: &mut H) {
        self.finish();
        let _span = tracing::trace_span!("phys_core.events.dispatch", events = self.events.len()).entered();
        for e in &self.events {
            hook.on_event(self.tick, e);
        }
    }
}

impl StateHash for TickEvents {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.tick);
        self.events.as_slice().hash_into(mix);
    }
}

/// Maps a solver-world shape (with its body and user-data word) to a stream entity id, as
/// [`TickEvents::push_world`] takes it. [`shape_entity`] is the default.
pub type EntityMap = fn(ShapeId, BodyId, u64) -> EntityId;

/// The solver world's events across the steps of one host frame ([`crate::World::set_frame_events`]).
///
/// Local output, like the per-step event buffers' readable side: never saved or hashed.
#[derive(Clone, Debug, Default)]
pub(crate) struct FrameEvents {
    map: Option<EntityMap>,
    events: Vec<TickEvent>,
    scratch: TickEvents,
}

impl FrameEvents {
    /// Whether steps append to the list.
    pub(crate) fn is_enabled(&self) -> bool {
        self.map.is_some()
    }

    /// Turn recording on with `map`, or off (and empty the list) with `None`.
    pub(crate) fn set_map(&mut self, map: Option<EntityMap>) {
        self.map = map;
        if map.is_none() {
            self.events.clear();
        }
    }

    /// The events since the last [`FrameEvents::clear`], in `(step, stream order)`.
    pub(crate) fn events(&self) -> &[TickEvent] {
        &self.events
    }

    /// Empty the list, keeping its capacity.
    pub(crate) fn clear(&mut self) {
        self.events.clear();
    }

    /// The list's allocated capacity in events.
    pub(crate) fn capacity(&self) -> usize {
        self.events.capacity()
    }

    /// Append the events of the step `world` just finished, stamped with `step`.
    pub(crate) fn record(&mut self, world: &World, step: u64) {
        let Some(map) = self.map else {
            return;
        };
        let _span = tracing::trace_span!("phys_core.events.frame", step).entered();
        self.scratch.begin_tick(step);
        self.scratch.push_world(world, map);
        self.scratch.finish();
        self.events.extend_from_slice(self.scratch.events());
    }
}

/// Solver-world feature id: the two shape slot indices, the record's `a` side in the high bits.
fn shape_feature(shape_a: ShapeId, shape_b: ShapeId, a_first: bool) -> u64 {
    let (hi, lo) = if a_first {
        (shape_a, shape_b)
    } else {
        (shape_b, shape_a)
    };
    (u64::from(hi.index) << 32) | u64::from(lo.index)
}

/// A solver-world contact record from the pair's manifold after the step: the deepest point's
/// midpoint, the deepest penetration, the largest pre-solve approach speed and the step's summed
/// normal impulse. `normal_ab` is the normal from `body_a` to `body_b` when the caller has it.
fn world_record(
    world: &World,
    body_a: BodyId,
    body_b: BodyId,
    a: EntityId,
    b: EntityId,
    normal_ab: Option<Vec3>,
) -> ContactRecord {
    let mut record = bare_record(a, b);
    let (center_a, center_b) = (world.center_of_mass(body_a), world.center_of_mass(body_b));
    let mid_center = center_a + (center_b - center_a).scale(0.5);
    let mut deepest = f32::INFINITY;
    let mut normal = None;
    // A compound pair or a mesh contact carries several manifolds: the record sums their impulses,
    // takes the largest approach speed, and reports the deepest point with its manifold's normal
    // (the first manifold's normal when no manifold has a point).
    let found = world.visit_manifolds_oriented(body_a, body_b, |manifold, a_is_contact_a| {
        let oriented = if a_is_contact_a {
            manifold.normal
        } else {
            -manifold.normal
        };
        if normal.is_none() {
            normal = Some(oriented);
        }
        for mp in manifold.points() {
            record.closing_speed = det_max(record.closing_speed, -mp.normal_velocity);
            record.normal_impulse += mp.total_normal_impulse;
            if mp.separation < deepest {
                deepest = mp.separation;
                normal = Some(oriented);
                record.point = mid_center + (mp.anchor_a + (mp.anchor_b - mp.anchor_a).scale(0.5));
            }
        }
    });
    if found {
        if let Some(n) = normal_ab.or(normal) {
            record.normal = n;
        }
        if deepest.is_finite() {
            record.penetration = det_max(-deepest, 0.0);
        }
    } else if let Some(n) = normal_ab {
        record.normal = n;
    }
    canonical(record)
}

/// The hookable step's touching pairs of the last tick: the state that turns per-tick records into
/// begin and end touch events.
///
/// A pair touches in a tick when the step wrote a record for it (the pair overlapped, or the step
/// pushed it apart). The list is sorted by `(a, b)` with `a < b`; it is saved and hashed, so a
/// restored tracker reports the same begin and end events as the original.
#[derive(Clone, Debug, Default)]
pub struct TouchTracker {
    touching: Vec<(EntityId, EntityId)>,
    /// This tick's pairs with the index of their first record; a reused buffer, never saved.
    current: Vec<(EntityId, EntityId, usize)>,
}

impl PartialEq for TouchTracker {
    fn eq(&self, other: &Self) -> bool {
        self.touching == other.touching
    }
}

impl Eq for TouchTracker {}

impl TouchTracker {
    /// An empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// The pairs touching after the last update, sorted.
    pub fn touching(&self) -> &[(EntityId, EntityId)] {
        &self.touching
    }

    /// Forget every pair (no end events are reported for them).
    pub fn clear(&mut self) {
        self.touching.clear();
    }

    /// Diff this tick's records against the last tick's pairs, pushing a begin event (the pair's
    /// first record) for each new pair and an end event for each pair that is gone.
    pub fn update(&mut self, records: &[ContactRecord], out: &mut TickEvents) {
        self.current.clear();
        self.current.extend(
            records
                .iter()
                .enumerate()
                .map(|(i, r)| (r.a.min(r.b), r.a.max(r.b), i)),
        );
        // The record index is the last key, so a pair's first record leads its run.
        self.current.sort_unstable();
        self.current.dedup_by_key(|e| (e.0, e.1));
        let (old, new) = (&self.touching, &self.current);
        let (mut i, mut j) = (0, 0);
        while i < old.len() || j < new.len() {
            let next_new = new.get(j).map(|e| (e.0, e.1));
            match (old.get(i).copied(), next_new) {
                (Some(o), Some(n)) if o == n => {
                    i += 1;
                    j += 1;
                }
                (Some(o), n) if n.is_none_or(|n| o < n) => {
                    out.push_record(
                        EventKind::EndTouch,
                        EventSource::Collide,
                        0,
                        bare_record(o.0, o.1),
                    );
                    i += 1;
                }
                _ => {
                    let r = records[new[j].2];
                    out.push_record(EventKind::BeginTouch, EventSource::Collide, 0, canonical(r));
                    j += 1;
                }
            }
        }
        self.touching.clear();
        self.touching.extend(self.current.iter().map(|e| (e.0, e.1)));
    }
}

impl StateHash for TouchTracker {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.touching.len() as u64);
        for &(a, b) in &self.touching {
            hash_entity(a, mix);
            hash_entity(b, mix);
        }
    }
}

impl DetState for TouchTracker {
    const STATE_TAG: [u8; 8] = *b"RGEVTTCH";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.seq(&self.touching, |w, &(a, b)| {
            w.u32(a.index);
            w.u32(a.generation);
            w.u32(b.index);
            w.u32(b.generation);
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let touching = r.seq(|r| {
            let a = EntityId {
                index: r.u32()?,
                generation: r.u32()?,
            };
            let b = EntityId {
                index: r.u32()?,
                generation: r.u32()?,
            };
            Ok((a, b))
        })?;
        if touching.windows(2).any(|w| w[0] >= w[1]) || touching.iter().any(|(a, b)| a >= b) {
            return Err(DetStateError::bad_value(
                "touch pairs are not sorted, distinct and a < b",
            ));
        }
        Ok(Self {
            touching,
            current: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::state::{restore, snapshot};

    fn id(index: u32) -> EntityId {
        EntityId { index, generation: 0 }
    }

    fn tracker(touching: Vec<(EntityId, EntityId)>) -> TouchTracker {
        TouchTracker {
            touching,
            current: Vec::new(),
        }
    }

    #[test]
    fn touch_tracker_round_trips() {
        let t = tracker(vec![(id(1), id(2)), (id(1), id(5)), (id(3), id(4))]);
        let bytes = snapshot(&t, 9).unwrap();
        let (tick, back): (u64, TouchTracker) = restore(&bytes).unwrap();
        assert_eq!(tick, 9);
        assert_eq!(back, t);
        assert_eq!(back.state_hash(), t.state_hash());
    }

    #[test]
    fn touch_tracker_load_rejects_unsorted_swapped_and_repeated_pairs() {
        for bad in [
            vec![(id(3), id(4)), (id(1), id(2))],
            vec![(id(2), id(1))],
            vec![(id(1), id(1))],
            vec![(id(1), id(2)), (id(1), id(2))],
        ] {
            let bytes = snapshot(&tracker(bad.clone()), 0).unwrap();
            assert!(restore::<TouchTracker>(&bytes).is_err(), "{bad:?} loaded");
        }
    }

    #[test]
    fn touch_tracker_keeps_the_first_record_of_a_pair() {
        let rec = |a: u32, b: u32, closing: f32| ContactRecord {
            closing_speed: closing,
            normal: Vec3::X,
            ..bare_record(id(a), id(b))
        };
        let mut t = TouchTracker::new();
        let mut out = TickEvents::new();
        // The same pair twice, the second time named the other way round.
        t.update(&[rec(4, 2, 3.0), rec(2, 4, 7.0)], &mut out);
        assert_eq!(out.len(), 1);
        let e = out.events()[0];
        assert_eq!((e.record.a, e.record.b), (id(2), id(4)));
        assert_eq!(e.record.closing_speed, 3.0);
        assert_eq!(e.record.normal, -Vec3::X, "canonical record flips the normal");
        assert_eq!(t.touching(), &[(id(2), id(4))]);
    }

    #[test]
    fn kinds_have_distinct_names_in_stream_order() {
        for w in EventKind::ALL.windows(2) {
            assert!(w[0] < w[1]);
            assert_ne!(w[0].name(), w[1].name());
        }
        let e = EntityId {
            index: 0xdead_beef,
            generation: 0x1234_5678,
        };
        assert_eq!(unpack_entity(pack_entity(e)), e);
    }
}
