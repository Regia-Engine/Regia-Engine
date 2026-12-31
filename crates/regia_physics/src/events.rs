// SPDX-License-Identifier: MPL-2.0
//! Physics events (specs/15 § 3): ECS messages raised by the step, plus the buffer the
//! backend fills with collision/contact-force events during the step.
//!
//! The backend's event handler (`backend::rapier`) pushes into a mutex-guarded buffer (a field
//! of [`PhysicsWorld`](crate::world::PhysicsWorld)) and the `flush_physics_events` system drains
//! it into `Messages<T>` after the step. Sensor colliders turn Started/Stopped pairs into
//! trigger events.
//!
//! # Order across steps
//!
//! Every message carries `step`, the fixed step that produced it ([`crate::PhysicsStats::steps`]
//! after that step, the first step is 1), and `seq`, its index among all physics messages of that
//! step. A frame that runs several fixed steps delivers every step's messages: a pair that begins,
//! ends and begins again inside one frame raises three messages, none merged or dropped. Each
//! typed channel is in `(step, seq)` order; [`PhysicsEvent`] carries all six kinds in one channel
//! in `(step, seq)` order, for a reader that needs the order across kinds.
//!
//! Delivery: the fixed steps of a frame run back to back before `Update`, and the app swaps
//! message buffers once per frame in `First`, so an `Update` reader sees every message of every
//! step of the frame. A frame that runs no fixed step delivers none; messages are never lost to a
//! frame without steps, they arrive with the frame whose steps produce them.
//!
//! Provenance: event names and thresholds follow rapier's `EventHandler` /
//! `ActiveEvents::CONTACT_FORCE_EVENTS` public API (Apache-2.0); trigger-vs-collision
//! splitting on `Collider::is_sensor` is Regia Engine's.

use std::sync::{Mutex, MutexGuard};

use regia_ecs::prelude::*;

use crate::components::ColliderHandle;

/// Two colliders began touching (specs/15 § 3).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct CollisionStarted {
    /// One participant.
    pub entity_a: Entity,
    /// The other participant.
    pub entity_b: Entity,
    /// The fixed step that produced the event ([`crate::PhysicsStats::steps`] after it; the first
    /// step is 1).
    pub step: u64,
    /// The event's index among every physics message of its step: `(step, seq)` is the order
    /// [`PhysicsEvent`] delivers.
    pub seq: u32,
    /// How fast the two surfaces were approaching along the contact normal when they met (m/s,
    /// never negative): the largest pre-solve closing speed over the contact's points, taken
    /// before the solver's response, so a hit reads the same whether the bodies then bounce or
    /// stop. `0.0` for a pair that started touching at rest or while separating.
    pub closing_speed: f32,
}

/// Two colliders stopped touching (specs/15 § 3).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct CollisionEnded {
    /// One participant.
    pub entity_a: Entity,
    /// The other participant.
    pub entity_b: Entity,
    /// The fixed step that produced the event ([`crate::PhysicsStats::steps`] after it; the first
    /// step is 1).
    pub step: u64,
    /// The event's index among every physics message of its step: `(step, seq)` is the order
    /// [`PhysicsEvent`] delivers.
    pub seq: u32,
}

/// An entity entered a sensor collider (specs/15 § 3).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct TriggerEnter {
    /// The entity owning the sensor collider.
    pub trigger: Entity,
    /// The entity that entered the volume.
    pub other: Entity,
    /// The fixed step that produced the event ([`crate::PhysicsStats::steps`] after it; the first
    /// step is 1).
    pub step: u64,
    /// The event's index among every physics message of its step: `(step, seq)` is the order
    /// [`PhysicsEvent`] delivers.
    pub seq: u32,
}

/// An entity left a sensor collider (specs/15 § 3).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct TriggerExit {
    /// The entity owning the sensor collider.
    pub trigger: Entity,
    /// The entity that left the volume.
    pub other: Entity,
    /// The fixed step that produced the event ([`crate::PhysicsStats::steps`] after it; the first
    /// step is 1).
    pub step: u64,
    /// The event's index among every physics message of its step: `(step, seq)` is the order
    /// [`PhysicsEvent`] delivers.
    pub seq: u32,
}

/// The total force on a contact pair crossed a collider's `contact_force_threshold`
/// (specs/15 § 3).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct ContactForce {
    /// One participant.
    pub entity_a: Entity,
    /// The other participant.
    pub entity_b: Entity,
    /// Total force magnitude on the contact pair (newtons).
    pub total_force: f32,
    /// The fixed step that produced the event ([`crate::PhysicsStats::steps`] after it; the first
    /// step is 1).
    pub step: u64,
    /// The event's index among every physics message of its step: `(step, seq)` is the order
    /// [`PhysicsEvent`] delivers.
    pub seq: u32,
}

/// A joint's constraint force crossed its `break_force` and the joint was removed
/// (specs/15 § 2).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct JointBroken {
    /// The entity that carried the [`Joint`](crate::components::Joint).
    pub entity: Entity,
    /// The body it was connected to.
    pub connected: Entity,
    /// The fixed step that produced the event ([`crate::PhysicsStats::steps`] after it; the first
    /// step is 1).
    pub step: u64,
    /// The event's index among every physics message of its step: `(step, seq)` is the order
    /// [`PhysicsEvent`] delivers.
    pub seq: u32,
}

/// Every physics message in one channel, in `(step, seq)` order (specs/15 § 3).
///
/// The typed channels carry the same events; read this one when the order between kinds matters
/// (a trigger exit before the collision it led to, a joint break before the bodies separate).
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub enum PhysicsEvent {
    /// See [`CollisionStarted`].
    CollisionStarted(CollisionStarted),
    /// See [`CollisionEnded`].
    CollisionEnded(CollisionEnded),
    /// See [`TriggerEnter`].
    TriggerEnter(TriggerEnter),
    /// See [`TriggerExit`].
    TriggerExit(TriggerExit),
    /// See [`ContactForce`].
    ContactForce(ContactForce),
    /// See [`JointBroken`].
    JointBroken(JointBroken),
}

impl PhysicsEvent {
    /// Every kind's name, in declaration order: the agent surface's `kinds` vocabulary.
    pub const KIND_NAMES: [&'static str; 6] = [
        "collision_started",
        "collision_ended",
        "trigger_enter",
        "trigger_exit",
        "contact_force",
        "joint_broken",
    ];

    /// The fixed step that produced the event.
    pub fn step(&self) -> u64 {
        match self {
            Self::CollisionStarted(e) => e.step,
            Self::CollisionEnded(e) => e.step,
            Self::TriggerEnter(e) => e.step,
            Self::TriggerExit(e) => e.step,
            Self::ContactForce(e) => e.step,
            Self::JointBroken(e) => e.step,
        }
    }

    /// The event's index within its step.
    pub fn seq(&self) -> u32 {
        match self {
            Self::CollisionStarted(e) => e.seq,
            Self::CollisionEnded(e) => e.seq,
            Self::TriggerEnter(e) => e.seq,
            Self::TriggerExit(e) => e.seq,
            Self::ContactForce(e) => e.seq,
            Self::JointBroken(e) => e.seq,
        }
    }

    /// The kind's stable name (one of [`PhysicsEvent::KIND_NAMES`]).
    pub fn kind_name(&self) -> &'static str {
        let index = match self {
            Self::CollisionStarted(_) => 0,
            Self::CollisionEnded(_) => 1,
            Self::TriggerEnter(_) => 2,
            Self::TriggerExit(_) => 3,
            Self::ContactForce(_) => 4,
            Self::JointBroken(_) => 5,
        };
        Self::KIND_NAMES[index]
    }

    /// The two entities: the pair for collisions and forces, `(trigger, other)` for triggers,
    /// `(entity, connected)` for a broken joint.
    pub fn entities(&self) -> (Entity, Entity) {
        match self {
            Self::CollisionStarted(e) => (e.entity_a, e.entity_b),
            Self::CollisionEnded(e) => (e.entity_a, e.entity_b),
            Self::TriggerEnter(e) => (e.trigger, e.other),
            Self::TriggerExit(e) => (e.trigger, e.other),
            Self::ContactForce(e) => (e.entity_a, e.entity_b),
            Self::JointBroken(e) => (e.entity, e.connected),
        }
    }
}

/// How many recent events [`EventLog`] keeps for the agent surface.
pub const RECENT_EVENT_CAPACITY: usize = 1024;

/// The most recent physics events and the per-frame count (agent `physics.events`,
/// `physics.stats`). A fixed-capacity ring: once full, each new event replaces the oldest, so it
/// allocates once.
#[derive(Debug, Clone)]
pub struct EventLog {
    recent: std::collections::VecDeque<LoggedEvent>,
    this_frame: u64,
    last_frame: u64,
    dropped_through_step: u64,
}

/// One event in the [`EventLog`], with the impulse over its step where the kind has one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoggedEvent {
    /// The event.
    pub event: PhysicsEvent,
    /// `ContactForce::total_force` times the fixed step length (newton-seconds); `None` for kinds
    /// without a force.
    pub impulse: Option<f32>,
}

impl Default for EventLog {
    fn default() -> Self {
        Self {
            recent: std::collections::VecDeque::with_capacity(RECENT_EVENT_CAPACITY),
            this_frame: 0,
            last_frame: 0,
            dropped_through_step: 0,
        }
    }
}

impl EventLog {
    /// Append one event, dropping the oldest when the ring is full.
    pub(crate) fn push(&mut self, event: PhysicsEvent, impulse: Option<f32>) {
        if self.recent.len() == RECENT_EVENT_CAPACITY
            && let Some(old) = self.recent.pop_front()
        {
            self.dropped_through_step = self.dropped_through_step.max(old.event.step());
        }
        self.recent.push_back(LoggedEvent { event, impulse });
        self.this_frame += 1;
    }

    /// Close the frame: the count of the frame that ends becomes [`EventLog::events_last_frame`].
    pub(crate) fn end_frame(&mut self) {
        self.last_frame = self.this_frame;
        self.this_frame = 0;
    }

    /// Events the fixed steps of the last completed frame delivered.
    pub fn events_last_frame(&self) -> u64 {
        self.last_frame
    }

    /// The kept events, oldest first, in `(step, seq)` order.
    pub fn recent(&self) -> impl DoubleEndedIterator<Item = &LoggedEvent> + ExactSizeIterator {
        self.recent.iter()
    }

    /// The highest step whose events the ring has started to drop (0 while nothing was dropped):
    /// a reader asking for events after an earlier step may miss some.
    pub fn dropped_through_step(&self) -> u64 {
        self.dropped_through_step
    }
}

/// Closes the frame's event count ([`EventLog::events_last_frame`]) and its query count
/// ([`PhysicsWorld::query_stats`](crate::PhysicsWorld::query_stats)); runs in `Last`.
pub fn close_physics_event_frame(physics: Option<ResMut<crate::world::PhysicsWorld>>) {
    if let Some(mut physics) = physics {
        let physics = physics.bypass_change_detection();
        physics.event_log.end_frame();
        physics.query_log.end_frame();
    }
}

/// A dynamic body fell asleep in the step that just ran (specs/15 § 3, ADR-14785).
///
/// Bodies report in rapier handle order, once per transition. A body created asleep
/// ([`RigidBody::start_asleep`](crate::RigidBody::start_asleep)) reports nothing until it wakes.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodySlept {
    /// The body's entity.
    pub entity: Entity,
    /// The physics step count after the step that put it to sleep.
    pub step: u64,
}

/// A sleeping dynamic body woke (specs/15 § 3, ADR-14785): from a contact, a joint, a force,
/// impulse, velocity or pose edit, a removed support or a gravity change. An awake body that
/// is woken again reports nothing.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyWoke {
    /// The body's entity.
    pub entity: Entity,
    /// The physics step count after the step that found it awake.
    pub step: u64,
}

/// The most recent sleep and wake transitions, oldest first, for tools that poll instead of
/// reading messages (the agent's `physics.sleep_events`). Holds at most
/// [`SleepEventLog::CAPACITY`] entries; older ones are dropped.
#[derive(Resource, Debug, Clone, Default)]
pub struct SleepEventLog {
    entries: std::collections::VecDeque<SleepLogEntry>,
    dropped: u64,
}

/// One logged sleep or wake transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SleepLogEntry {
    /// The body's entity.
    pub entity: Entity,
    /// The step count stamped on the message.
    pub step: u64,
    /// `true` when the body fell asleep, `false` when it woke.
    pub slept: bool,
}

impl SleepEventLog {
    /// Most entries kept.
    pub const CAPACITY: usize = 4096;

    /// Appends one transition, dropping the oldest when full.
    pub(crate) fn push(&mut self, entry: SleepLogEntry) {
        if self.entries.len() == Self::CAPACITY {
            self.entries.pop_front();
            self.dropped += 1;
        }
        self.entries.push_back(entry);
    }

    /// Entries with a step count greater than `since_step`, oldest first.
    pub fn since(&self, since_step: u64) -> impl Iterator<Item = &SleepLogEntry> {
        self.entries.iter().filter(move |e| e.step > since_step)
    }

    /// Entries dropped because the log was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

/// One raw event buffered during a step, before entity mapping.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RawEvent {
    /// A collider pair started or stopped touching (either side may be a sensor).
    Pair {
        /// `true` when the pair began touching.
        started: bool,
        /// First collider.
        a: ColliderHandle,
        /// Second collider.
        b: ColliderHandle,
        /// Pre-solve closing speed along the contact normal (m/s, `>= 0`); `0.0` for a pair that
        /// stopped touching and for sensor pairs.
        closing_speed: f32,
    },
    /// A contact pair's total force crossed its threshold.
    Force {
        /// First collider.
        a: ColliderHandle,
        /// Second collider.
        b: ColliderHandle,
        /// Total force magnitude (newtons).
        magnitude: f32,
    },
    /// A joint broke (entities already resolved).
    BrokenJoint {
        /// The entity that carried the joint.
        entity: Entity,
        /// The connected body's entity.
        connected: Entity,
    },
    /// A dynamic body fell asleep (`slept`) or woke (entity already resolved).
    Sleep {
        /// The body's entity.
        entity: Entity,
        /// Step count stamped on the message.
        step: u64,
        /// `true` for asleep, `false` for woke.
        slept: bool,
    },
}

/// The step's event buffer (a field of `PhysicsWorld`).
#[derive(Default)]
pub(crate) struct EventBuffer {
    raw: Mutex<Vec<RawEvent>>,
}

impl EventBuffer {
    /// Takes all buffered events, leaving the buffer empty.
    pub(crate) fn drain(&self) -> Vec<RawEvent> {
        let mut guard = self.lock();
        std::mem::take(&mut *guard)
    }

    /// Buffers one event (the step handler and the joint-break check).
    pub(crate) fn push(&self, event: RawEvent) {
        self.lock().push(event);
    }

    /// Locks without propagating poisoning (the critical sections are panic-free pushes).
    fn lock(&self) -> MutexGuard<'_, Vec<RawEvent>> {
        self.raw.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_drains_once() {
        let buffer = EventBuffer::default();
        buffer.push(RawEvent::Force {
            a: ColliderHandle::from_rapier(rapier3d::geometry::ColliderHandle::from_raw_parts(1, 0)),
            b: ColliderHandle::from_rapier(rapier3d::geometry::ColliderHandle::from_raw_parts(2, 0)),
            magnitude: 5.0,
        });
        buffer.push(RawEvent::Force {
            a: ColliderHandle::from_rapier(rapier3d::geometry::ColliderHandle::from_raw_parts(1, 0)),
            b: ColliderHandle::from_rapier(rapier3d::geometry::ColliderHandle::from_raw_parts(2, 0)),
            magnitude: 6.0,
        });
        assert_eq!(buffer.drain().len(), 2);
        assert!(buffer.drain().is_empty(), "drain is destructive");
    }
}
