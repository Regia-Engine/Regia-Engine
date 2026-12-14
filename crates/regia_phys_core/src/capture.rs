// SPDX-License-Identifier: MPL-2.0
//! The per-step capture hook: a backend-neutral, read-only window on each fixed step for a physics
//! recorder (spec 15 "Capture hook", ADR-14718).
//!
//! A [`StepObserver`] attached with [`World::set_observer`] is called once after every fixed step
//! with a [`StepInfo`] (step index, fixed `dt`, the step's index within the frame) and a
//! [`StepView`] that borrows the world's state. When the observer asks for it
//! ([`StepObserver::solver_substeps`]), it is also called after every solver sub-step with
//! [`StepInfo::solver_substep`] set and a view of the sub-step's body states.
//!
//! **Channels.** The observer names what it reads with a [`CaptureChannels`] mask. The view hands
//! out only the enabled channels: a disabled channel's accessor returns `None`, and its records
//! are never built. Records are built on demand while the observer walks them; nothing is cloned
//! out of the world.
//!
//! **Cost.** With no observer attached the hook is one branch on an `Option` per step and per
//! sub-step, and nothing is allocated. Scene queries and the swept mover report through a
//! [`QueryTap`] only when one is attached and the QUERIES or CHARACTERS bit is set.
//!
//! **Determinism.** The observer sees `&World` or plain records and cannot reach `&mut World`. It
//! is not part of the saved state ([`crate::Snapshot`]) or the state hash ([`crate::StateHash`]);
//! a cloned world has no observer. Attaching one never changes a Strict step's bits.

use core::fmt;
use core::ops::{BitOr, BitOrAssign};
use std::sync::Mutex;

use crate::body::BodyType;
use crate::geom::shape::ShapeKind;
use crate::island::AWAKE_SET;
use crate::joint::{JointId, JointType};
use crate::linalg::{Quaternion, Vec3};
use crate::solver::BodyState;
use crate::world::World;

/// The channels a capture observer reads, as a bit set.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CaptureChannels(u32);

impl CaptureChannels {
    /// No channel.
    pub const NONE: Self = Self(0);
    /// Body poses, velocities, sleep state, type and mass, every step.
    pub const BODIES: Self = Self(1 << 0);
    /// Shape geometry and surface data, keyed: a shape is reported again only after it changed.
    pub const SHAPES: Self = Self(1 << 1);
    /// Touching contact manifolds: points, normal, depth and normal impulse.
    pub const CONTACTS: Self = Self(1 << 2);
    /// Scene queries: inputs, filter and hits.
    pub const QUERIES: Self = Self(1 << 3);
    /// Joints: kind, bodies, anchor error, impulse and break state.
    pub const JOINTS: Self = Self(1 << 4);
    /// Character (swept mover) moves: start, target, end and the move's outcome.
    pub const CHARACTERS: Self = Self(1 << 5);
    /// Broadphase proxy boxes.
    pub const BROADPHASE: Self = Self(1 << 6);
    /// Gameplay debug draws (spheres, boxes, lines, arrows, text) queued for the step.
    pub const USER: Self = Self(1 << 7);
    /// Every channel.
    pub const ALL: Self = Self(0xFF);
    /// The channels on by default: bodies, shapes, contacts and user draws.
    pub const DEFAULT: Self = Self(Self::BODIES.0 | Self::SHAPES.0 | Self::CONTACTS.0 | Self::USER.0);

    /// Every channel with its protocol name, in bit order.
    pub const NAMED: [(&'static str, Self); 8] = [
        ("bodies", Self::BODIES),
        ("shapes", Self::SHAPES),
        ("contacts", Self::CONTACTS),
        ("queries", Self::QUERIES),
        ("joints", Self::JOINTS),
        ("characters", Self::CHARACTERS),
        ("broadphase", Self::BROADPHASE),
        ("user", Self::USER),
    ];

    /// The raw bits.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// A mask from raw bits; bits outside [`CaptureChannels::ALL`] are dropped.
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits & Self::ALL.0)
    }

    /// Whether every bit of `other` is set.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether any bit of `other` is set.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// The bits of both masks.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The bits set in both masks.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// The bits of `self` that are not in `other`.
    #[must_use]
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// Whether no bit is set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The channel with protocol name `name` (`"bodies"`, `"contacts"`, ...), if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::NAMED.iter().find(|(n, _)| *n == name).map(|(_, c)| *c)
    }

    /// The protocol names of the set channels, in bit order.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        Self::NAMED
            .into_iter()
            .filter(move |(_, c)| self.contains(*c))
            .map(|(n, _)| n)
    }
}

impl Default for CaptureChannels {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl BitOr for CaptureChannels {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

impl BitOrAssign for CaptureChannels {
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

impl fmt::Debug for CaptureChannels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

/// Which step an observer call reports.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepInfo {
    /// The world's step count after this step (the first step is `1`). Sub-step calls carry the
    /// index of the step they belong to.
    pub step: u64,
    /// The fixed step length, seconds. Sub-step calls carry the step's length too; the sub-step
    /// length is `dt / substeps`.
    pub dt: f32,
    /// The step's index within the current frame, from `0`, counted since the last
    /// [`World::begin_frame`].
    pub frame_step: u32,
    /// `Some(i)` for the call after solver sub-step `i` (from `0`), `None` for the step call.
    pub solver_substep: Option<u32>,
}

/// A body at the end of a step (or a sub-step).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyRecord {
    /// The backend's stable body id (a [`crate::BodyId`] index in this crate, the entity bits in
    /// the facade).
    pub id: u64,
    /// Body origin, world.
    pub position: [f32; 3],
    /// Body rotation as `[x, y, z, w]`.
    pub rotation: [f32; 4],
    /// Linear velocity of the center of mass, m/s.
    pub linear_velocity: [f32; 3],
    /// Angular velocity, rad/s.
    pub angular_velocity: [f32; 3],
    /// Whether the body is awake.
    pub awake: bool,
    /// Static, dynamic or kinematic.
    pub body_type: BodyType,
    /// Mass, kg (`0` for static and kinematic bodies).
    pub mass: f32,
}

/// A body's shape, reported when it first appears and again after every change.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeRecord {
    /// The owning body's id.
    pub body: u64,
    /// The geometry kind.
    pub kind: ShapeKind,
    /// Lower corner of the shape's world bounds at the reporting step.
    pub aabb_min: [f32; 3],
    /// Upper corner of the shape's world bounds at the reporting step.
    pub aabb_max: [f32; 3],
    /// Coulomb friction.
    pub friction: f32,
    /// Restitution.
    pub restitution: f32,
    /// Whether the shape is a sensor.
    pub is_sensor: bool,
    /// Collision category bits.
    pub category_bits: u64,
    /// Collision mask bits.
    pub mask_bits: u64,
    /// The step that first reports the shape's current data.
    pub revision: u64,
}

/// Most points one [`ContactRecord`] carries.
pub const CONTACT_RECORD_POINTS: usize = 4;

/// One point of a [`ContactRecord`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContactPointRecord {
    /// The point, world.
    pub position: [f32; 3],
    /// Penetration depth, meters: positive when the shapes overlap, negative for a speculative gap.
    pub depth: f32,
    /// Normal impulse summed over the step, N·s.
    pub normal_impulse: f32,
}

/// One touching contact manifold between two bodies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactRecord {
    /// The first body's id.
    pub a: u64,
    /// The second body's id.
    pub b: u64,
    /// Unit normal from `a` to `b`, world.
    pub normal: [f32; 3],
    /// Points; the first `point_count` are valid.
    pub points: [ContactPointRecord; CONTACT_RECORD_POINTS],
    /// Number of valid points.
    pub point_count: u8,
}

impl ContactRecord {
    /// The valid points.
    #[must_use]
    pub fn points(&self) -> &[ContactPointRecord] {
        &self.points[..usize::from(self.point_count).min(CONTACT_RECORD_POINTS)]
    }
}

/// A joint at the end of a step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct JointRecord {
    /// The backend's stable joint id.
    pub id: u64,
    /// The joint kind.
    pub kind: JointType,
    /// The first body's id.
    pub body_a: u64,
    /// The second body's id.
    pub body_b: u64,
    /// Distance between the two world anchors, meters.
    pub error: f32,
    /// Linear constraint impulse of the step, N·s.
    pub impulse: f32,
    /// Whether the joint reached its break threshold this step.
    pub broken: bool,
}

/// A broadphase proxy box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProxyRecord {
    /// The owning body's id.
    pub id: u64,
    /// Lower corner of the fat box.
    pub min: [f32; 3],
    /// Upper corner of the fat box.
    pub max: [f32; 3],
    /// Whether the proxy belongs to a dynamic body.
    pub dynamic: bool,
    /// Whether the proxy's body is awake.
    pub awake: bool,
}

/// What a gameplay debug draw shows.
#[derive(Clone, Debug, PartialEq)]
pub enum UserShape {
    /// A sphere.
    Sphere {
        /// Center, world.
        center: [f32; 3],
        /// Radius, meters.
        radius: f32,
    },
    /// An oriented box.
    Box {
        /// Center, world.
        center: [f32; 3],
        /// Half extents, meters.
        half_extents: [f32; 3],
        /// Rotation as `[x, y, z, w]`.
        rotation: [f32; 4],
    },
    /// A line segment.
    Line {
        /// Start, world.
        from: [f32; 3],
        /// End, world.
        to: [f32; 3],
    },
    /// An arrow from `from` to `to`.
    Arrow {
        /// Tail, world.
        from: [f32; 3],
        /// Head, world.
        to: [f32; 3],
    },
    /// A text label.
    Text {
        /// Anchor, world.
        at: [f32; 3],
        /// The text.
        text: String,
    },
}

/// One gameplay debug draw on the USER channel.
#[derive(Clone, Debug, PartialEq)]
pub struct UserDraw {
    /// A caller-chosen tag the recorder groups draws by.
    pub tag: String,
    /// Linear RGBA color.
    pub color: [f32; 4],
    /// The entity (or body) the draw belongs to, as raw id bits.
    pub entity: Option<u64>,
    /// What to draw.
    pub shape: UserShape,
}

/// The kind of a captured scene query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryKind {
    /// A ray cast.
    Ray,
    /// A linear shape cast.
    ShapeCast,
    /// A shape or box overlap.
    Overlap,
    /// A closest-point query.
    ClosestPoint,
}

/// A captured query's filter, backend-neutral.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilterRecord {
    /// The layer or mask bits the query sees.
    pub mask: u64,
    /// The query's own category bits (`0` when the backend has none).
    pub category: u64,
    /// Whether static geometry is included.
    pub include_statics: bool,
    /// Whether bodies are included.
    pub include_bodies: bool,
}

/// One hit of a captured query.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryHitRecord {
    /// The hit object's stable id.
    pub id: u64,
    /// Whether the hit object is static geometry.
    pub is_static: bool,
    /// Fraction along the cast (`0` for overlaps; distance for closest-point queries).
    pub fraction: f32,
    /// Hit point, world.
    pub point: [f32; 3],
    /// Hit normal, world.
    pub normal: [f32; 3],
}

/// A captured scene query: inputs, filter and hits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryRecord<'a> {
    /// The query kind.
    pub kind: QueryKind,
    /// Start of the cast, or the query point or shape center.
    pub origin: [f32; 3],
    /// The cast translation (`[0; 3]` for overlap and closest-point queries).
    pub translation: [f32; 3],
    /// Maximum fraction of the translation, or maximum distance for closest-point queries.
    pub max_fraction: f32,
    /// The filter.
    pub filter: FilterRecord,
    /// The hits, in the query's result order.
    pub hits: &'a [QueryHitRecord],
}

/// A captured character (swept mover) move.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterMoveRecord {
    /// The mover's caller-chosen id.
    pub id: u64,
    /// Start position.
    pub start: [f32; 3],
    /// Velocity in.
    pub velocity: [f32; 3],
    /// The target position asked for.
    pub target: [f32; 3],
    /// End position.
    pub end: [f32; 3],
    /// Velocity out, clipped by the contact planes.
    pub end_velocity: [f32; 3],
    /// Whether the move hit anything.
    pub hit: bool,
    /// Whether the move ended on ground.
    pub grounded: bool,
    /// Slide passes run.
    pub passes: u32,
}

/// A backend's read-only state for one step, walked by a [`StepView`].
///
/// Each method calls `f` once per record in the backend's stable order (body id, contact pair
/// order, joint id). Records are built on the fly; a method whose channel the backend does not
/// support visits nothing and leaves the channel out of [`StepSource::supported`].
pub trait StepSource {
    /// Visit every live body.
    fn visit_bodies(&self, f: &mut dyn FnMut(&BodyRecord));
    /// Visit the shapes whose current data was first reported at step `since` or later.
    fn visit_shapes(&self, since: u64, f: &mut dyn FnMut(&ShapeRecord));
    /// Visit every touching contact manifold.
    fn visit_contacts(&self, f: &mut dyn FnMut(&ContactRecord));
    /// Visit every live joint.
    fn visit_joints(&self, f: &mut dyn FnMut(&JointRecord));
    /// Visit every broadphase proxy.
    fn visit_proxies(&self, f: &mut dyn FnMut(&ProxyRecord));
    /// The channels this source fills; the rest visit nothing.
    fn supported(&self) -> CaptureChannels {
        CaptureChannels::ALL
    }
}

/// The read-only view an observer gets for one step or sub-step.
pub struct StepView<'a> {
    source: &'a dyn StepSource,
    channels: CaptureChannels,
    user: &'a [UserDraw],
}

impl<'a> StepView<'a> {
    /// A view of `source` exposing only `channels`, with the step's user draws.
    #[must_use]
    pub fn new(source: &'a dyn StepSource, channels: CaptureChannels, user: &'a [UserDraw]) -> Self {
        Self {
            source,
            channels,
            user,
        }
    }

    /// The channels this view exposes.
    #[must_use]
    pub fn channels(&self) -> CaptureChannels {
        self.channels
    }

    /// The channels the backend fills; an enabled channel outside this set is empty.
    #[must_use]
    pub fn supported(&self) -> CaptureChannels {
        self.source.supported()
    }

    fn gate(&self, channel: CaptureChannels) -> Option<&'a dyn StepSource> {
        self.channels.contains(channel).then_some(self.source)
    }

    /// The bodies, when the BODIES channel is enabled.
    #[must_use]
    pub fn bodies(&self) -> Option<Records<'a, BodyRecord>> {
        self.gate(CaptureChannels::BODIES)
            .map(|s| Records::new(s, Visit::Bodies))
    }

    /// The shapes, when the SHAPES channel is enabled.
    #[must_use]
    pub fn shapes(&self) -> Option<Shapes<'a>> {
        self.gate(CaptureChannels::SHAPES).map(|source| Shapes { source })
    }

    /// The touching contact manifolds, when the CONTACTS channel is enabled.
    #[must_use]
    pub fn contacts(&self) -> Option<Records<'a, ContactRecord>> {
        self.gate(CaptureChannels::CONTACTS)
            .map(|s| Records::new(s, Visit::Contacts))
    }

    /// The joints, when the JOINTS channel is enabled.
    #[must_use]
    pub fn joints(&self) -> Option<Records<'a, JointRecord>> {
        self.gate(CaptureChannels::JOINTS)
            .map(|s| Records::new(s, Visit::Joints))
    }

    /// The broadphase proxies, when the BROADPHASE channel is enabled.
    #[must_use]
    pub fn proxies(&self) -> Option<Records<'a, ProxyRecord>> {
        self.gate(CaptureChannels::BROADPHASE)
            .map(|s| Records::new(s, Visit::Proxies))
    }

    /// The step's user draws, when the USER channel is enabled.
    #[must_use]
    pub fn user(&self) -> Option<&'a [UserDraw]> {
        self.channels.contains(CaptureChannels::USER).then_some(self.user)
    }
}

impl fmt::Debug for StepView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StepView")
            .field("channels", &self.channels)
            .field("user", &self.user.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
enum Visit {
    Bodies,
    Contacts,
    Joints,
    Proxies,
}

/// One channel's records, walked in the backend's stable order.
pub struct Records<'a, T> {
    source: &'a dyn StepSource,
    visit: Visit,
    _record: core::marker::PhantomData<fn(&T)>,
}

impl<'a, T> Records<'a, T> {
    fn new(source: &'a dyn StepSource, visit: Visit) -> Self {
        Self {
            source,
            visit,
            _record: core::marker::PhantomData,
        }
    }
}

macro_rules! records_for_each {
    ($ty:ty, $variant:ident, $method:ident) => {
        impl Records<'_, $ty> {
            /// Call `f` once per record.
            pub fn for_each(&self, mut f: impl FnMut(&$ty)) {
                if let Visit::$variant = self.visit {
                    self.source.$method(&mut f);
                }
            }

            /// Number of records.
            #[must_use]
            pub fn count(&self) -> usize {
                let mut n = 0usize;
                self.for_each(|_| n += 1);
                n
            }
        }
    };
}

records_for_each!(BodyRecord, Bodies, visit_bodies);
records_for_each!(ContactRecord, Contacts, visit_contacts);
records_for_each!(JointRecord, Joints, visit_joints);
records_for_each!(ProxyRecord, Proxies, visit_proxies);

/// The shape channel: shapes are keyed, so a step reports only the ones that changed.
pub struct Shapes<'a> {
    source: &'a dyn StepSource,
}

impl Shapes<'_> {
    /// Call `f` for every shape whose current data was first reported at step `step` or later.
    /// Pass [`StepInfo::step`] to get the shapes new or changed in this step.
    pub fn changed_since(&self, step: u64, mut f: impl FnMut(&ShapeRecord)) {
        self.source.visit_shapes(step, &mut f);
    }

    /// Call `f` for every shape.
    pub fn all(&self, f: impl FnMut(&ShapeRecord)) {
        self.changed_since(0, f);
    }
}

/// A per-step capture observer (a physics recorder). See the module docs for the contract.
pub trait StepObserver: Send {
    /// The channels to capture. Read when the observer is attached and again after every step
    /// call.
    fn channels(&self) -> CaptureChannels;

    /// Whether to be called after every solver sub-step as well. Read with
    /// [`StepObserver::channels`].
    ///
    /// Sub-step calls come from the scalar reference solver's base-rate batch. Islands on a 2x or
    /// 4x priority rate solve in a later batch of the same step, and the Fast-mode wide solver
    /// reports no sub-steps; both still get the per-step call.
    fn solver_substeps(&self) -> bool {
        false
    }

    /// Called after every fixed step, and after every solver sub-step when asked for.
    fn on_step(&mut self, info: &StepInfo, view: &StepView<'_>);

    /// Called for every scene query run through a tapped query world, when QUERIES is enabled.
    fn on_query(&mut self, _query: &QueryRecord<'_>) {}

    /// Called for every tapped character move, when CHARACTERS is enabled.
    fn on_character_move(&mut self, _record: &CharacterMoveRecord) {}
}

/// Where scene queries and swept movers report to: the world (or a facade) holding an observer.
pub trait QueryTap: Sync {
    /// The attached observer's channels, or [`CaptureChannels::NONE`].
    fn capture_channels(&self) -> CaptureChannels;
    /// Hand `query` to the observer.
    fn capture_query(&self, query: &QueryRecord<'_>);
    /// Hand `record` to the observer.
    fn capture_character_move(&self, record: &CharacterMoveRecord);
}

/// An optional [`QueryTap`] reference: `Copy`, with a `Debug` that hides the target.
#[derive(Clone, Copy, Default)]
pub struct TapRef<'a>(pub Option<&'a dyn QueryTap>);

impl<'a> TapRef<'a> {
    /// The tap when it is attached and `channel` is enabled.
    #[inline]
    #[must_use]
    pub fn wants(self, channel: CaptureChannels) -> Option<&'a dyn QueryTap> {
        match self.0 {
            Some(t) if t.capture_channels().contains(channel) => Some(t),
            _ => None,
        }
    }
}

impl fmt::Debug for TapRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "TapRef(attached)"
        } else {
            "TapRef(none)"
        })
    }
}

/// A [`Vec3`] as `[x, y, z]`.
#[inline]
#[must_use]
pub fn v3(v: Vec3) -> [f32; 3] {
    [v.x, v.y, v.z]
}

/// A [`Quaternion`] as `[x, y, z, w]`.
#[inline]
#[must_use]
pub fn quat4(q: Quaternion) -> [f32; 4] {
    [q.v.x, q.v.y, q.v.z, q.s]
}

// ----- the world's side -----

/// The attached observer and its bookkeeping.
pub(crate) struct CaptureState {
    observer: Mutex<Box<dyn StepObserver>>,
    channels: CaptureChannels,
    substeps: bool,
    frame_step: u32,
    /// Per body: the step that first reports the body's current shape data.
    shape_marks: Vec<u64>,
    user: Vec<UserDraw>,
}

impl CaptureState {
    fn observer(&mut self) -> &mut dyn StepObserver {
        let obs = match self.observer.get_mut() {
            Ok(o) => o,
            Err(poisoned) => poisoned.into_inner(),
        };
        &mut **obs
    }

    fn refresh(&mut self) {
        let channels = self.observer().channels();
        let substeps = self.observer().solver_substeps();
        self.channels = channels;
        self.substeps = substeps;
    }
}

/// The world's observer slot. A clone is empty: the observer belongs to one world.
#[derive(Default)]
pub(crate) struct CaptureSlot(Option<Box<CaptureState>>);

impl Clone for CaptureSlot {
    fn clone(&self) -> Self {
        Self(None)
    }
}

impl fmt::Debug for CaptureSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(s) => f
                .debug_struct("CaptureSlot")
                .field("channels", &s.channels)
                .finish(),
            None => f.write_str("CaptureSlot(none)"),
        }
    }
}

/// A [`World`] with its shape marks, walked as a [`StepSource`] after a step.
struct WorldSource<'a> {
    world: &'a World,
    shape_marks: &'a [u64],
}

/// A [`World`] in the middle of a solve: awake bodies read their sub-step states.
struct SubstepSource<'a> {
    world: &'a World,
    states: &'a [BodyState],
}

fn body_record(world: &World, index: usize, state: Option<&BodyState>) -> BodyRecord {
    let b = &world.bodies[index];
    let (position, rotation, v, w) = match state {
        Some(s) => {
            let q = s.dq.mul_quat(b.transform.q).normalize();
            let center = b.center + s.dp;
            (center - q.rotate(b.local_center), q, s.v, s.w)
        }
        None => (
            b.transform.p,
            b.transform.q,
            b.linear_velocity,
            b.angular_velocity,
        ),
    };
    BodyRecord {
        id: index as u64,
        position: v3(position),
        rotation: quat4(rotation),
        linear_velocity: v3(v),
        angular_velocity: v3(w),
        awake: b.set_index == AWAKE_SET,
        body_type: b.body_type,
        mass: b.mass,
    }
}

impl StepSource for WorldSource<'_> {
    fn visit_bodies(&self, f: &mut dyn FnMut(&BodyRecord)) {
        for (i, b) in self.world.bodies.iter().enumerate() {
            if b.alive {
                f(&body_record(self.world, i, None));
            }
        }
    }

    fn visit_shapes(&self, since: u64, f: &mut dyn FnMut(&ShapeRecord)) {
        for (i, b) in self.world.bodies.iter().enumerate() {
            let mark = self.shape_marks.get(i).copied().unwrap_or(0);
            if !b.alive || mark < since {
                continue;
            }
            let s = &b.shape;
            f(&ShapeRecord {
                body: i as u64,
                kind: s.geometry.kind(),
                aabb_min: v3(s.aabb.lower),
                aabb_max: v3(s.aabb.upper),
                friction: s.material.friction,
                restitution: s.material.restitution,
                is_sensor: s.is_sensor,
                category_bits: s.filter.category_bits,
                mask_bits: s.filter.mask_bits,
                revision: mark,
            });
        }
    }

    fn visit_contacts(&self, f: &mut dyn FnMut(&ContactRecord)) {
        let world = self.world;
        for c in &world.contacts {
            if !c.alive || !c.sim.touching() {
                continue;
            }
            let a = c.edges[0].body_id;
            let b = c.edges[1].body_id;
            let center_a = world.bodies[a as usize].center;
            for m in c.sim.manifolds() {
                let mut points = [ContactPointRecord::default(); CONTACT_RECORD_POINTS];
                let mut n = 0usize;
                for (slot, p) in points.iter_mut().zip(m.points()) {
                    *slot = ContactPointRecord {
                        position: v3(center_a + p.anchor_a),
                        depth: -p.separation,
                        normal_impulse: p.total_normal_impulse,
                    };
                    n += 1;
                }
                f(&ContactRecord {
                    a: a as u64,
                    b: b as u64,
                    normal: v3(m.normal),
                    points,
                    point_count: n as u8,
                });
            }
        }
    }

    fn visit_joints(&self, f: &mut dyn FnMut(&JointRecord)) {
        let world = self.world;
        for (i, slot) in world.joints.joints.iter().enumerate() {
            let Some(j) = slot else { continue };
            let id = JointId(i as i32);
            let error = world.joint_separation(id).map_or(0.0, Vec3::length);
            let (impulse, _) = j.reaction(1.0);
            f(&JointRecord {
                id: i as u64,
                kind: j.kind.joint_type(),
                body_a: j.body_a as u64,
                body_b: j.body_b as u64,
                error,
                impulse,
                broken: world.joints.events.iter().any(|e| e.joint_id == id),
            });
        }
    }

    fn visit_proxies(&self, f: &mut dyn FnMut(&ProxyRecord)) {
        for (i, b) in self.world.bodies.iter().enumerate() {
            if b.alive {
                f(&ProxyRecord {
                    id: i as u64,
                    min: v3(b.shape.fat_aabb.lower),
                    max: v3(b.shape.fat_aabb.upper),
                    dynamic: b.body_type == BodyType::Dynamic,
                    awake: b.set_index == AWAKE_SET,
                });
            }
        }
    }
}

impl StepSource for SubstepSource<'_> {
    fn visit_bodies(&self, f: &mut dyn FnMut(&BodyRecord)) {
        for (i, b) in self.world.bodies.iter().enumerate() {
            if !b.alive {
                continue;
            }
            let state = if b.set_index == AWAKE_SET {
                usize::try_from(b.local_index)
                    .ok()
                    .and_then(|k| self.states.get(k))
            } else {
                None
            };
            f(&body_record(self.world, i, state));
        }
    }

    fn visit_shapes(&self, _since: u64, _f: &mut dyn FnMut(&ShapeRecord)) {}
    fn visit_contacts(&self, _f: &mut dyn FnMut(&ContactRecord)) {}
    fn visit_joints(&self, _f: &mut dyn FnMut(&JointRecord)) {}
    fn visit_proxies(&self, _f: &mut dyn FnMut(&ProxyRecord)) {}

    fn supported(&self) -> CaptureChannels {
        CaptureChannels::BODIES
    }
}

impl World {
    /// Attach a capture observer, replacing (and dropping) any previous one, or detach with `None`.
    ///
    /// Every live body's shape is reported on the next step. The observer is not saved, hashed or
    /// cloned, and never changes the simulation.
    pub fn set_observer(&mut self, observer: Option<Box<dyn StepObserver>>) {
        self.capture = CaptureSlot(observer.map(|observer| {
            let mut state = CaptureState {
                observer: Mutex::new(observer),
                channels: CaptureChannels::NONE,
                substeps: false,
                frame_step: 0,
                shape_marks: vec![self.step_count.saturating_add(1); self.bodies.len()],
                user: Vec::new(),
            };
            state.refresh();
            Box::new(state)
        }));
    }

    /// Detach the observer and hand it back.
    pub fn take_observer(&mut self) -> Option<Box<dyn StepObserver>> {
        self.capture.0.take().map(|s| match s.observer.into_inner() {
            Ok(o) => o,
            Err(poisoned) => poisoned.into_inner(),
        })
    }

    /// Whether a capture observer is attached.
    #[must_use]
    pub fn has_observer(&self) -> bool {
        self.capture.0.is_some()
    }

    /// The attached observer's channels, or [`CaptureChannels::NONE`].
    #[must_use]
    pub fn capture_channels(&self) -> CaptureChannels {
        self.capture
            .0
            .as_ref()
            .map_or(CaptureChannels::NONE, |s| s.channels)
    }

    /// Start a new frame: the next step reports [`StepInfo::frame_step`] `0`.
    pub fn begin_frame(&mut self) {
        if let Some(s) = self.capture.0.as_deref_mut() {
            s.frame_step = 0;
        }
    }

    /// Queue a gameplay debug draw for the next step's USER channel. Dropped when no observer is
    /// attached or USER is off.
    pub fn capture_user_draw(&mut self, draw: UserDraw) {
        if let Some(s) = self.capture.0.as_deref_mut()
            && s.channels.contains(CaptureChannels::USER)
        {
            s.user.push(draw);
        }
    }

    /// Mark body `index`'s shape as changed: the next step reports it again.
    #[inline]
    pub(crate) fn capture_mark_shape(&mut self, index: usize) {
        if let Some(s) = self.capture.0.as_deref_mut() {
            let next = self.step_count.saturating_add(1);
            if s.shape_marks.len() <= index {
                s.shape_marks.resize(index + 1, next);
            }
            s.shape_marks[index] = next;
        }
    }

    /// Whether the solver should call [`World::capture_substep`] after each sub-step.
    #[inline]
    pub(crate) fn capture_wants_substeps(&self) -> bool {
        self.capture.0.as_ref().is_some_and(|s| s.substeps)
    }

    /// Report solver sub-step `substep` of the running step to the observer.
    pub(crate) fn capture_substep(&mut self, states: &[BodyState], substep: u32, dt: f32) {
        let Some(mut state) = self.capture.0.take() else {
            return;
        };
        let info = StepInfo {
            step: self.step_count.saturating_add(1),
            dt,
            frame_step: state.frame_step,
            solver_substep: Some(substep),
        };
        let source = SubstepSource { world: self, states };
        let channels = state.channels.intersection(CaptureChannels::BODIES);
        let view = StepView::new(&source, channels, &[]);
        state.observer().on_step(&info, &view);
        self.capture.0 = Some(state);
    }

    /// Report the finished step to the observer. One branch when none is attached.
    #[inline]
    pub(crate) fn capture_after_step(&mut self, dt: f32) {
        if self.capture.0.is_some() {
            self.capture_step_slow(dt);
        }
    }

    #[cold]
    fn capture_step_slow(&mut self, dt: f32) {
        let Some(mut state) = self.capture.0.take() else {
            return;
        };
        let info = StepInfo {
            step: self.step_count,
            dt,
            frame_step: state.frame_step,
            solver_substep: None,
        };
        {
            let st = &mut *state;
            let source = WorldSource {
                world: self,
                shape_marks: &st.shape_marks,
            };
            let view = StepView::new(&source, st.channels, &st.user);
            let obs = match st.observer.get_mut() {
                Ok(o) => o,
                Err(poisoned) => poisoned.into_inner(),
            };
            obs.on_step(&info, &view);
        }
        state.user.clear();
        state.frame_step = state.frame_step.saturating_add(1);
        state.refresh();
        self.capture.0 = Some(state);
    }

    fn with_capture_observer(&self, channel: CaptureChannels, f: impl FnOnce(&mut dyn StepObserver)) {
        let Some(s) = self.capture.0.as_deref() else {
            return;
        };
        if !s.channels.contains(channel) {
            return;
        }
        let mut guard = match s.observer.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut **guard);
    }
}

impl QueryTap for World {
    fn capture_channels(&self) -> CaptureChannels {
        World::capture_channels(self)
    }

    fn capture_query(&self, query: &QueryRecord<'_>) {
        self.with_capture_observer(CaptureChannels::QUERIES, |o| o.on_query(query));
    }

    fn capture_character_move(&self, record: &CharacterMoveRecord) {
        self.with_capture_observer(CaptureChannels::CHARACTERS, |o| o.on_character_move(record));
    }
}
