// SPDX-License-Identifier: MPL-2.0
//! The physics recorder: per-step captures of the rapier world for scrubbing and inspection
//! (ADR-15296).
//!
//! [`PhysicsRecorder`] is a resource with a state machine ([`RecorderState`]) and at most one
//! [`Capture`]. While it is recording, [`capture_physics_step`] runs in `FixedUpdate` after
//! [`PhysicsStep`](crate::PhysicsStep) and appends one [`StepFrame`] per physics step, holding the
//! channels that are on ([`RecordChannels`]): body poses and velocities, the collider shape table
//! (written when a collider appears or changes), contact points, joints and broad-phase bounds.
//! Scene queries made through [`crate::PhysicsQuery`] and character moves made through the
//! framework controller are queued on a [`CaptureInbox`] and folded into the next frame. Game code
//! can push the same records through [`PhysicsRecorder::record_query_with`],
//! [`PhysicsRecorder::record_character_with`] and the `draw_*` calls. Each push checks the state
//! first and builds nothing while the recorder is idle or the channel is off. A capture can be
//! written to a `.physrec` file and opened on another machine with [`write_physrec`] and
//! [`read_physrec`].
//!
//! The recorder lives in its own [`PhysicsRecorderPlugin`] rather than in `PhysicsPlugin`, so apps
//! that never record keep the same `FixedUpdate` graph (and the same system order) as before.
//!
//! A capture is split into segments: when the world's step counter does not advance past the last
//! captured step (play restarted, the world was replaced), the next frame opens a new segment and
//! the recorder keeps going. A byte budget ([`DEFAULT_CAP_BYTES`]) bounds a capture: the step that
//! would cross it is not written, the recorder stops with [`StopReason::CapReached`] and every step
//! written before stays readable.
//!
//! Provenance: reads rapier3d's public body, collider, contact-manifold and joint data
//! (Apache-2.0); the capture model is original (`docs/provenance.md`).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use regia_app::prelude::*;
use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use tracing::debug_span;

mod file;
mod inbox;

pub use file::{
    MAX_PHYSREC_FILE_BYTES, PHYSREC_FORMAT, PHYSREC_VERSION, PhysrecError, canonical_physrec_bytes,
    physrec_migration_sources, physrec_schema_fingerprint, read_physrec, read_physrec_file, write_physrec,
    write_physrec_file,
};
pub use inbox::{CaptureInbox, drain_into as drain_capture_inbox, inbox_live, sync_inbox};

use crate::components::{Joint, JointKind};
use crate::convert::{from_rapier_pose, from_rapier_vec3};
use crate::world::PhysicsWorld;

/// Default byte budget of one capture: 2 GiB of estimated record size.
pub const DEFAULT_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Smallest byte budget [`PhysicsRecorder::set_cap_bytes`] accepts.
pub const MIN_CAP_BYTES: u64 = 1024;

/// Every channel name, in the fixed order [`RecordChannels::names`] reports.
pub const CHANNEL_NAMES: [&str; 8] = [
    "bodies",
    "shapes",
    "contacts",
    "joints",
    "queries",
    "characters",
    "broadphase",
    "user",
];

/// Which kinds of data a capture records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordChannels {
    /// Body poses, velocities, sleep state, kind and mass.
    pub bodies: bool,
    /// The collider shape table: shape type, local pose, extents, sensor flag.
    pub shapes: bool,
    /// Contact points with normal, separation and normal impulse.
    pub contacts: bool,
    /// Joints: bodies, anchors, anchor gap, impulses, broken flag.
    pub joints: bool,
    /// Scene queries pushed through [`PhysicsRecorder::record_query_with`].
    pub queries: bool,
    /// Character moves pushed through [`PhysicsRecorder::record_character_with`].
    pub characters: bool,
    /// World-space bounds of every collider, each step.
    pub broadphase: bool,
    /// User draws pushed through the `draw_*` calls.
    pub user: bool,
}

impl Default for RecordChannels {
    /// Bodies, shapes, contacts and user draws on; the costlier channels off.
    fn default() -> Self {
        Self {
            bodies: true,
            shapes: true,
            contacts: true,
            joints: false,
            queries: false,
            characters: false,
            broadphase: false,
            user: true,
        }
    }
}

impl RecordChannels {
    /// Every channel.
    pub const ALL: Self = Self {
        bodies: true,
        shapes: true,
        contacts: true,
        joints: true,
        queries: true,
        characters: true,
        broadphase: true,
        user: true,
    };

    /// No channel.
    pub const NONE: Self = Self {
        bodies: false,
        shapes: false,
        contacts: false,
        joints: false,
        queries: false,
        characters: false,
        broadphase: false,
        user: false,
    };

    /// Turns on the channel named `name` (one of [`CHANNEL_NAMES`]); false for an unknown name.
    pub fn enable(&mut self, name: &str) -> bool {
        match name {
            "bodies" => self.bodies = true,
            "shapes" => self.shapes = true,
            "contacts" => self.contacts = true,
            "joints" => self.joints = true,
            "queries" => self.queries = true,
            "characters" => self.characters = true,
            "broadphase" => self.broadphase = true,
            "user" => self.user = true,
            _ => return false,
        }
        true
    }

    /// The enabled channels' names, in [`CHANNEL_NAMES`] order.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        let on = [
            self.bodies,
            self.shapes,
            self.contacts,
            self.joints,
            self.queries,
            self.characters,
            self.broadphase,
            self.user,
        ];
        CHANNEL_NAMES
            .iter()
            .zip(on)
            .filter_map(|(name, on)| on.then_some(*name))
            .collect()
    }
}

/// Why a recording stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// [`PhysicsRecorder::stop`] was called.
    User,
    /// The next step would have crossed the capture's byte budget.
    CapReached,
}

impl StopReason {
    /// Stable name: `user` or `cap_reached`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::CapReached => "cap_reached",
        }
    }
}

/// The recorder's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RecorderState {
    /// Nothing recorded yet.
    #[default]
    Idle,
    /// Capturing every physics step.
    Recording,
    /// A recording ended; its capture stays readable until the next start.
    Stopped(StopReason),
}

impl RecorderState {
    /// Stable name: `idle`, `recording` or `stopped`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Recording => "recording",
            Self::Stopped(_) => "stopped",
        }
    }
}

/// The kind of a recorded body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedBodyKind {
    /// Moved by the solver.
    Dynamic,
    /// Moved by its pose or velocity target.
    Kinematic,
    /// Never moves.
    Static,
}

impl RecordedBodyKind {
    /// Stable name: `dynamic`, `kinematic` or `static`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dynamic => "dynamic",
            Self::Kinematic => "kinematic",
            Self::Static => "static",
        }
    }
}

/// One body at the end of a step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyRecord {
    /// The owning entity.
    pub entity: Entity,
    /// Body kind.
    pub kind: RecordedBodyKind,
    /// World translation, meters.
    pub translation: Vec3,
    /// World rotation.
    pub rotation: Quat,
    /// Linear velocity, m/s.
    pub linvel: Vec3,
    /// Angular velocity, rad/s.
    pub angvel: Vec3,
    /// Asleep in the island manager.
    pub sleeping: bool,
    /// Mass, kg (0 for static and kinematic bodies).
    pub mass: f32,
}

/// One collider of the shape table, written when it first appears and again when it changes.
#[derive(Debug, Clone, PartialEq)]
pub struct ShapeRecord {
    /// The collider's entity.
    pub collider: Entity,
    /// The entity of the body it is attached to, if any.
    pub body: Option<Entity>,
    /// The shape type, as the collision library names it (`Ball`, `Cuboid`, `Capsule`, …).
    pub shape: String,
    /// Half extents of the shape's local bounds, meters.
    pub half_extents: Vec3,
    /// Translation relative to the body (world translation without a body).
    pub local_translation: Vec3,
    /// Rotation relative to the body (world rotation without a body).
    pub local_rotation: Quat,
    /// A sensor (reports overlaps, no contact response).
    pub sensor: bool,
}

/// One contact point of a colliding pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContactRecord {
    /// First collider's entity.
    pub collider1: Option<Entity>,
    /// Second collider's entity.
    pub collider2: Option<Entity>,
    /// Entity of the first collider's body.
    pub body1: Option<Entity>,
    /// Entity of the second collider's body.
    pub body2: Option<Entity>,
    /// World position of the point on the first collider, meters.
    pub point: Vec3,
    /// World contact normal, pointing from the first collider to the second.
    pub normal: Vec3,
    /// Signed separation, meters: negative while penetrating, positive for a predicted contact.
    pub distance: f32,
    /// Normal impulse the solver applied to the first body, N·s.
    pub impulse: f32,
}

/// The kind of a recorded joint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedJointKind {
    /// All axes locked.
    Fixed,
    /// One rotation axis free.
    Revolute,
    /// One translation axis free.
    Prismatic,
    /// Ball and socket.
    Spherical,
    /// Distance range.
    Distance,
    /// Swing cone and twist range.
    SwingTwist,
    /// Joint without its component (removed in the same step).
    Unknown,
}

impl RecordedJointKind {
    /// Stable lowercase name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Revolute => "revolute",
            Self::Prismatic => "prismatic",
            Self::Spherical => "spherical",
            Self::Distance => "distance",
            Self::SwingTwist => "swing_twist",
            Self::Unknown => "unknown",
        }
    }

    fn of(kind: &JointKind) -> Self {
        match kind {
            JointKind::Fixed => Self::Fixed,
            JointKind::Revolute { .. } => Self::Revolute,
            JointKind::Prismatic { .. } => Self::Prismatic,
            JointKind::Spherical { .. } => Self::Spherical,
            JointKind::Distance { .. } => Self::Distance,
            JointKind::SwingTwist { .. } => Self::SwingTwist,
            JointKind::Gear { .. }
            | JointKind::RackAndPinion { .. }
            | JointKind::Pulley { .. }
            | JointKind::Path { .. } => Self::Unknown,
        }
    }
}

/// One joint at the end of a step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JointRecord {
    /// The joint's entity.
    pub entity: Entity,
    /// Joint kind.
    pub kind: RecordedJointKind,
    /// Entity of the first body.
    pub body1: Option<Entity>,
    /// Entity of the second body.
    pub body2: Option<Entity>,
    /// World anchor on the first body, meters.
    pub anchor1: Vec3,
    /// World anchor on the second body, meters.
    pub anchor2: Vec3,
    /// Distance between the two anchors, meters (the positional error of a locked joint).
    pub error: f32,
    /// Linear impulse of the locked axes on the last substep, N·s: world space under the phys_v2
    /// backend, the joint frame of the first body under the rapier backend.
    pub linear_impulse: Vec3,
    /// Angular impulse of the locked axes on the last substep, N·m·s, in the same frame as
    /// `linear_impulse`.
    pub angular_impulse: Vec3,
    /// The joint broke (break force or torque) and stays out of the solver.
    pub broken: bool,
}

/// The kind of a recorded scene query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedQueryKind {
    /// A ray cast.
    Ray,
    /// A shape cast (sweep).
    ShapeCast,
    /// An overlap test.
    Overlap,
    /// A point projection or containment test.
    Point,
}

impl RecordedQueryKind {
    /// Stable name: `ray`, `shape_cast`, `overlap` or `point`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ray => "ray",
            Self::ShapeCast => "shape_cast",
            Self::Overlap => "overlap",
            Self::Point => "point",
        }
    }

    /// Parses [`Self::as_str`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "ray" => Some(Self::Ray),
            "shape_cast" => Some(Self::ShapeCast),
            "overlap" => Some(Self::Overlap),
            "point" => Some(Self::Point),
            _ => None,
        }
    }
}

/// One hit of a recorded query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QueryHit {
    /// The collider's entity.
    pub entity: Option<Entity>,
    /// World hit point, meters.
    pub point: Vec3,
    /// World surface normal at the hit.
    pub normal: Vec3,
    /// Distance along the cast, meters (0 for overlaps).
    pub distance: f32,
}

/// One scene query with its inputs and results.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryRecord {
    /// Query kind.
    pub kind: RecordedQueryKind,
    /// Who asked: a free-form tag the caller sets (system or feature name).
    pub tag: String,
    /// World origin (ray start, shape center, point), meters.
    pub origin: Vec3,
    /// Unit cast direction (zero for overlaps and points).
    pub direction: Vec3,
    /// Maximum cast distance, meters.
    pub max_distance: f32,
    /// The collision-layer mask the filter used.
    pub filter_mask: u32,
    /// Hits, nearest first for casts.
    pub hits: Vec<QueryHit>,
}

/// One character-controller move.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharacterRecord {
    /// The character's entity.
    pub entity: Entity,
    /// The motion the controller was asked for, meters.
    pub desired: Vec3,
    /// The motion it applied after collisions, meters.
    pub applied: Vec3,
    /// Grounded after the move.
    pub grounded: bool,
    /// World translation after the move, meters.
    pub translation: Vec3,
}

/// World-space bounds of one collider.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BroadphaseRecord {
    /// The collider's entity.
    pub collider: Option<Entity>,
    /// Minimum corner, meters.
    pub min: Vec3,
    /// Maximum corner, meters.
    pub max: Vec3,
}

/// The geometry of a user draw.
#[derive(Debug, Clone, PartialEq)]
pub enum UserShape {
    /// A sphere outline.
    Sphere {
        /// Center, meters.
        center: Vec3,
        /// Radius, meters.
        radius: f32,
    },
    /// An oriented box outline.
    Box {
        /// Center, meters.
        center: Vec3,
        /// Half extents, meters.
        half_extents: Vec3,
        /// Orientation.
        rotation: Quat,
    },
    /// A line segment.
    Line {
        /// Start, meters.
        from: Vec3,
        /// End, meters.
        to: Vec3,
    },
    /// An arrow from `from` to `to`.
    Arrow {
        /// Tail, meters.
        from: Vec3,
        /// Head, meters.
        to: Vec3,
    },
    /// A text label.
    Text {
        /// Anchor, meters.
        at: Vec3,
        /// The label.
        text: String,
    },
}

impl UserShape {
    /// Stable name: `sphere`, `box`, `line`, `arrow` or `text`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Sphere { .. } => "sphere",
            Self::Box { .. } => "box",
            Self::Line { .. } => "line",
            Self::Arrow { .. } => "arrow",
            Self::Text { .. } => "text",
        }
    }
}

/// One user draw with its tag, color and optional entity.
#[derive(Debug, Clone, PartialEq)]
pub struct UserDrawRecord {
    /// Tag for filtering (for example `ai.sight` or `weapons.trace`).
    pub tag: String,
    /// Linear RGBA.
    pub color: [f32; 4],
    /// The entity the draw belongs to, if any.
    pub entity: Option<Entity>,
    /// Geometry.
    pub shape: UserShape,
}

/// Everything recorded for one physics step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepFrame {
    /// Segment index within the capture (0 for the first).
    pub segment: u32,
    /// The world's step counter after this step (1 after the first step of a world).
    pub step: u64,
    /// The fixed step length, seconds.
    pub dt: f32,
    /// Wall-clock time of the capture, seconds since the Unix epoch (aligns captures of
    /// different processes; never used by the simulation).
    pub wall_secs: f64,
    /// Bodies (channel `bodies`).
    pub bodies: Vec<BodyRecord>,
    /// Shape-table changes this step (channel `shapes`).
    pub shapes: Vec<ShapeRecord>,
    /// Contact points (channel `contacts`).
    pub contacts: Vec<ContactRecord>,
    /// Joints (channel `joints`).
    pub joints: Vec<JointRecord>,
    /// Scene queries made against this step's world (channel `queries`).
    pub queries: Vec<QueryRecord>,
    /// Character moves (channel `characters`).
    pub characters: Vec<CharacterRecord>,
    /// Collider bounds (channel `broadphase`).
    pub broadphase: Vec<BroadphaseRecord>,
    /// User draws (channel `user`).
    pub user: Vec<UserDrawRecord>,
}

impl StepFrame {
    /// The record of `entity`'s body, if it was recorded.
    #[must_use]
    pub fn body(&self, entity: Entity) -> Option<&BodyRecord> {
        self.bodies.iter().find(|b| b.entity == entity)
    }

    /// Contact points where `entity` is either collider or either body.
    pub fn contacts_of(&self, entity: Entity) -> impl Iterator<Item = &ContactRecord> {
        let e = Some(entity);
        self.contacts
            .iter()
            .filter(move |c| c.collider1 == e || c.collider2 == e || c.body1 == e || c.body2 == e)
    }

    /// The record of the joint on `entity`, if it was recorded.
    #[must_use]
    pub fn joint(&self, entity: Entity) -> Option<&JointRecord> {
        self.joints.iter().find(|j| j.entity == entity)
    }

    /// Queries matching `filter`.
    pub fn queries_matching<'a>(
        &'a self,
        filter: &'a QueryFilterSpec,
    ) -> impl Iterator<Item = &'a QueryRecord> {
        self.queries.iter().filter(move |q| filter.matches(q))
    }

    /// User draws whose tag starts with `tag_prefix` (all draws for an empty prefix).
    pub fn user_draws<'a>(&'a self, tag_prefix: &'a str) -> impl Iterator<Item = &'a UserDrawRecord> {
        self.user.iter().filter(move |d| d.tag.starts_with(tag_prefix))
    }

    /// Estimated heap and inline size of the frame, bytes (the capture budget counts this).
    #[must_use]
    pub fn estimated_bytes(&self) -> u64 {
        use std::mem::size_of;
        let mut bytes = size_of::<Self>()
            + self.bodies.len() * size_of::<BodyRecord>()
            + self.contacts.len() * size_of::<ContactRecord>()
            + self.joints.len() * size_of::<JointRecord>()
            + self.characters.len() * size_of::<CharacterRecord>()
            + self.broadphase.len() * size_of::<BroadphaseRecord>();
        bytes += self
            .shapes
            .iter()
            .map(|s| size_of::<ShapeRecord>() + s.shape.len())
            .sum::<usize>();
        bytes += self.queries.iter().map(query_bytes).sum::<usize>();
        bytes += self.user.iter().map(user_bytes).sum::<usize>();
        bytes as u64
    }
}

fn query_bytes(q: &QueryRecord) -> usize {
    std::mem::size_of::<QueryRecord>() + q.tag.len() + q.hits.len() * std::mem::size_of::<QueryHit>()
}

fn user_bytes(d: &UserDrawRecord) -> usize {
    let text = match &d.shape {
        UserShape::Text { text, .. } => text.len(),
        _ => 0,
    };
    std::mem::size_of::<UserDrawRecord>() + d.tag.len() + text
}

/// A filter over recorded queries; every set field must match.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryFilterSpec {
    /// Only this kind.
    pub kind: Option<RecordedQueryKind>,
    /// Only tags starting with this prefix.
    pub tag_prefix: Option<String>,
    /// Only queries with at least one hit (`true`) or with none (`false`).
    pub hit: Option<bool>,
    /// Only queries that hit this collider entity.
    pub hit_entity: Option<Entity>,
}

impl QueryFilterSpec {
    /// Whether `q` passes the filter.
    #[must_use]
    pub fn matches(&self, q: &QueryRecord) -> bool {
        self.kind.is_none_or(|k| k == q.kind)
            && self.tag_prefix.as_deref().is_none_or(|p| q.tag.starts_with(p))
            && self.hit.is_none_or(|h| h == !q.hits.is_empty())
            && self
                .hit_entity
                .is_none_or(|e| q.hits.iter().any(|hit| hit.entity == Some(e)))
    }
}

/// One contiguous run of steps of a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentInfo {
    /// Segment index.
    pub index: u32,
    /// Index into [`Capture::frames`] of the segment's first frame.
    pub first_frame: usize,
    /// Frames in the segment.
    pub frames: usize,
    /// Step of the first frame.
    pub first_step: u64,
    /// Step of the last frame.
    pub last_step: u64,
}

/// A recording: frames of one source, split into segments.
#[derive(Debug, Clone, PartialEq)]
pub struct Capture {
    /// Id the recorder handed out at start (unique per recorder).
    pub id: u64,
    /// Source label (the process or world the frames came from).
    pub source: String,
    /// Channels recorded.
    pub channels: RecordChannels,
    /// Byte budget.
    pub cap_bytes: u64,
    /// Estimated bytes written so far.
    pub bytes: u64,
    /// Frames in capture order.
    pub frames: Vec<StepFrame>,
    /// Segments in capture order.
    pub segments: Vec<SegmentInfo>,
}

impl Capture {
    /// An empty capture.
    #[must_use]
    pub fn new(id: u64, source: impl Into<String>, channels: RecordChannels, cap_bytes: u64) -> Self {
        Self {
            id,
            source: source.into(),
            channels,
            cap_bytes,
            bytes: 0,
            frames: Vec::new(),
            segments: Vec::new(),
        }
    }

    /// The frame of `step` in `segment` (the last segment when `None`).
    #[must_use]
    pub fn frame_at(&self, segment: Option<u32>, step: u64) -> Option<&StepFrame> {
        let seg = match segment {
            Some(index) => self.segments.get(index as usize)?,
            None => self.segments.last()?,
        };
        let end = seg.first_frame.checked_add(seg.frames)?;
        let frames = self.frames.get(seg.first_frame..end)?;
        // Steps inside a segment rise strictly, so a binary search finds the frame.
        frames
            .binary_search_by_key(&step, |f| f.step)
            .ok()
            .map(|i| &frames[i])
    }

    /// `entity`'s body record at `step` of `segment`.
    #[must_use]
    pub fn body_at(&self, segment: Option<u32>, step: u64, entity: Entity) -> Option<&BodyRecord> {
        self.frame_at(segment, step)?.body(entity)
    }

    /// The latest shape record of `collider` written at or before `step` of `segment`.
    #[must_use]
    pub fn shape_at(&self, segment: Option<u32>, step: u64, collider: Entity) -> Option<&ShapeRecord> {
        let seg = match segment {
            Some(index) => self.segments.get(index as usize)?,
            None => self.segments.last()?,
        };
        let end = seg.first_frame.checked_add(seg.frames)?;
        let frames = self.frames.get(seg.first_frame..end)?;
        let upto = frames.partition_point(|f| f.step <= step);
        // Walk back from `step`: the first frame holding the collider has its latest record.
        frames[..upto]
            .iter()
            .rev()
            .find_map(|f| f.shapes.iter().rfind(|s| s.collider == collider))
    }

    /// Appends `frame`, opening a new segment when its step does not follow the last one.
    /// Returns false (and drops the frame) when it would cross the byte budget.
    pub fn push_frame(&mut self, frame: StepFrame) -> bool {
        self.push_frame_within(frame, self.cap_bytes)
    }

    /// Appends `frame` while estimated bytes stay at or below `max_bytes`, opening a new segment
    /// when its step does not follow the last one.
    pub(crate) fn push_frame_within(&mut self, mut frame: StepFrame, max_bytes: u64) -> bool {
        let size = frame.estimated_bytes();
        if self.bytes.saturating_add(size) > max_bytes {
            return false;
        }
        let new_segment = self.segments.last().is_none_or(|s| frame.step <= s.last_step);
        if new_segment {
            let index = u32::try_from(self.segments.len()).unwrap_or(u32::MAX);
            self.segments.push(SegmentInfo {
                index,
                first_frame: self.frames.len(),
                frames: 0,
                first_step: frame.step,
                last_step: frame.step,
            });
        }
        let Some(seg) = self.segments.last_mut() else {
            return false;
        };
        seg.frames += 1;
        seg.last_step = frame.step;
        frame.segment = seg.index;
        self.bytes += size;
        self.frames.push(frame);
        true
    }
}

/// Frames of several captures aligned on one step: the frame of `step` in each capture's
/// `segment` (last segment when `None`), `None` where a capture has no such step.
#[must_use]
pub fn align_by_step<'a>(
    captures: &[&'a Capture],
    segment: Option<u32>,
    step: u64,
) -> Vec<Option<&'a StepFrame>> {
    captures.iter().map(|c| c.frame_at(segment, step)).collect()
}

/// Frames of several captures aligned on wall-clock time: for each capture, the last frame
/// captured at or before `wall_secs` (seconds since the Unix epoch), `None` before its first.
#[must_use]
pub fn align_by_wall_clock<'a>(captures: &[&'a Capture], wall_secs: f64) -> Vec<Option<&'a StepFrame>> {
    captures
        .iter()
        .map(|c| {
            let after = c.frames.partition_point(|f| f.wall_secs <= wall_secs);
            after.checked_sub(1).map(|i| &c.frames[i])
        })
        .collect()
}

/// Counters of the recorder (tests and the agent read these).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecorderStats {
    /// Times the capture system ran. Stays put while the recorder is not recording.
    pub captures: u64,
    /// Pushed records (queries, character moves, draws) dropped because no frame took them.
    pub dropped: u64,
}

/// A snapshot of the recorder for status displays.
#[derive(Debug, Clone, PartialEq)]
pub struct RecorderStatus {
    /// State.
    pub state: RecorderState,
    /// Id of the current or last capture.
    pub capture_id: Option<u64>,
    /// Channels of the current or last capture (the next start's default otherwise).
    pub channels: RecordChannels,
    /// Frames captured.
    pub frames: usize,
    /// Segments captured.
    pub segments: usize,
    /// Estimated bytes written.
    pub bytes: u64,
    /// Byte budget.
    pub cap_bytes: u64,
    /// First and last step of the last segment.
    pub step_range: Option<(u64, u64)>,
    /// Counters.
    pub stats: RecorderStats,
}

/// A shared copy of a capture. The play world publishes into it; the editor keeps the `Arc` after
/// play stops so a scrub still has the frames, and the next play session resumes the same capture.
#[derive(Clone)]
pub struct CaptureHandle {
    inner: Arc<Mutex<Capture>>,
}

impl std::fmt::Debug for CaptureHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let capture = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
        f.debug_struct("CaptureHandle")
            .field("id", &capture.id)
            .field("frames", &capture.frames.len())
            .field("bytes", &capture.bytes)
            .finish()
    }
}

impl CaptureHandle {
    /// A handle holding `capture`.
    #[must_use]
    pub fn from_capture(capture: Capture) -> Self {
        Self {
            inner: Arc::new(Mutex::new(capture)),
        }
    }

    /// Whether `self` and `other` point to the same shared capture allocation.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Runs `f` on the shared capture.
    pub fn with_capture<R>(&self, f: impl FnOnce(&Capture) -> R) -> R {
        let capture = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
        f(&capture)
    }

    /// Encodes the shared capture. Empty captures fail with [`PhysrecError::Empty`].
    pub fn save_bytes(&self) -> Result<Vec<u8>, PhysrecError> {
        self.with_capture(write_physrec)
    }

    /// Copies `local` into the shared capture. One new frame is appended; a same-length change
    /// replaces the last frame (earlier frames are not edited). Anything else replaces the whole
    /// capture.
    fn follow(&self, local: &Capture) {
        let mut shared = self.inner.lock().unwrap_or_else(|poison| poison.into_inner());
        if shared.id != local.id {
            *shared = local.clone();
            return;
        }
        if shared.frames.len() + 1 == local.frames.len() {
            let Some(frame) = local.frames.last() else {
                *shared = local.clone();
                return;
            };
            let pushed = shared.push_frame(frame.clone());
            if !pushed || shared.bytes != local.bytes || shared.segments.len() != local.segments.len() {
                *shared = local.clone();
            }
            return;
        }
        if shared.frames.len() == local.frames.len() && !shared.frames.is_empty() {
            let last = shared.frames.len() - 1;
            if shared.bytes != local.bytes
                || shared.segments != local.segments
                || shared.frames[last] != local.frames[last]
            {
                shared.frames[last] = local.frames[last].clone();
                shared.bytes = local.bytes;
                shared.segments.clone_from(&local.segments);
                shared.cap_bytes = local.cap_bytes;
                shared.channels = local.channels;
                shared.source.clone_from(&local.source);
            }
            return;
        }
        if shared.frames.len() != local.frames.len()
            || shared.bytes != local.bytes
            || shared.segments != local.segments
        {
            *shared = local.clone();
        }
    }
}

/// The physics recorder resource. See the module docs.
#[derive(Resource, Debug)]
pub struct PhysicsRecorder {
    state: RecorderState,
    capture: Option<Capture>,
    next_id: u64,
    cap_bytes: u64,
    /// Records pushed before the capture's first frame; the first frame takes them.
    pending: StepFrame,
    /// Last shape record per collider entity (bits), to write the table only on change.
    shape_cache: BTreeMap<u64, ShapeKey>,
    stats: RecorderStats,
    /// Mirror of `capture` for a scrubber that outlives this world. `None` until the first start.
    shared: Option<CaptureHandle>,
}

impl Default for PhysicsRecorder {
    fn default() -> Self {
        Self {
            state: RecorderState::Idle,
            capture: None,
            next_id: 1,
            cap_bytes: DEFAULT_CAP_BYTES,
            pending: StepFrame::default(),
            shape_cache: BTreeMap::new(),
            stats: RecorderStats::default(),
            shared: None,
        }
    }
}

/// The part of a shape record compared to decide whether it changed.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ShapeKey {
    body: Option<Entity>,
    shape_type: u32,
    half_extents: Vec3,
    local_translation: Vec3,
    local_rotation: Quat,
    sensor: bool,
}

impl PhysicsRecorder {
    /// Starts a new capture of `channels` labeled `source`, dropping the previous capture;
    /// returns its id. Restarts when already recording.
    pub fn start(&mut self, channels: RecordChannels, source: impl Into<String>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        // Drop the previous mirror first so the new capture is not published into it.
        self.shared = None;
        self.capture = Some(Capture::new(id, source, channels, self.cap_bytes));
        self.pending = StepFrame::default();
        self.shape_cache.clear();
        self.state = RecorderState::Recording;
        let _ = self.ensure_handle();
        id
    }

    /// Stops recording; the capture stays readable. Returns false when it was not recording.
    pub fn stop(&mut self) -> bool {
        self.stop_with(StopReason::User)
    }

    fn stop_with(&mut self, reason: StopReason) -> bool {
        if self.state != RecorderState::Recording {
            return false;
        }
        self.state = RecorderState::Stopped(reason);
        self.pending = StepFrame::default();
        self.publish();
        true
    }

    /// The shared mirror of the current capture, publishing into an existing one of the same id
    /// or cloning once when the id changed.
    pub fn ensure_handle(&mut self) -> Option<CaptureHandle> {
        let id = self.capture.as_ref()?.id;
        if let Some(shared) = &self.shared {
            let same = shared.with_capture(|capture| capture.id == id);
            if same {
                if self.is_recording() {
                    self.publish();
                }
                return self.shared.clone();
            }
        }
        let capture = self.capture.as_ref()?.clone();
        let handle = CaptureHandle::from_capture(capture);
        self.shared = Some(handle.clone());
        Some(handle)
    }

    /// Continues `handle`'s capture. The next step that does not follow its last step opens a
    /// new segment.
    pub fn resume_capture(&mut self, handle: &CaptureHandle) {
        self.install_handle(handle.clone(), RecorderState::Recording);
    }

    /// Installs `handle` as a stopped capture, so a scrub reads it and recording does not resume
    /// until [`Self::start`] or [`Self::resume_capture`].
    pub fn bind_handle(&mut self, handle: CaptureHandle) {
        self.install_handle(handle, RecorderState::Stopped(StopReason::User));
    }

    fn install_handle(&mut self, handle: CaptureHandle, state: RecorderState) {
        let capture = handle.with_capture(Clone::clone);
        if capture.id >= self.next_id {
            self.next_id = capture.id.saturating_add(1);
        }
        self.capture = Some(capture);
        self.shared = Some(handle);
        self.state = state;
        self.pending = StepFrame::default();
        self.shape_cache.clear();
    }

    /// Replaces the current capture with the one encoded in `bytes` and leaves the recorder stopped.
    pub fn open_bytes(&mut self, bytes: &[u8]) -> Result<CaptureHandle, PhysrecError> {
        let capture = read_physrec(bytes)?;
        let handle = CaptureHandle::from_capture(capture);
        self.bind_handle(handle.clone());
        Ok(handle)
    }

    /// Encodes the current capture. Fails with [`PhysrecError::Empty`] when it has no frames.
    pub fn save_bytes(&self) -> Result<Vec<u8>, PhysrecError> {
        match self.capture.as_ref() {
            Some(capture) => write_physrec(capture),
            None => Err(PhysrecError::Empty),
        }
    }

    /// Folds inbox records into the capture. Records that arrive after a stop, or after the cap
    /// stops recording, increment [`RecorderStats::dropped`].
    pub(crate) fn take_pushed(
        &mut self,
        queries: Vec<QueryRecord>,
        characters: Vec<CharacterRecord>,
        user: Vec<UserDrawRecord>,
    ) {
        if queries.is_empty() && characters.is_empty() && user.is_empty() {
            return;
        }
        let mut dropped = 0u64;
        for record in queries {
            if !self.is_recording() {
                dropped += 1;
                continue;
            }
            let bytes = query_bytes(&record);
            self.push_stored(bytes, |frame| frame.queries.push(record));
        }
        for record in characters {
            if !self.is_recording() {
                dropped += 1;
                continue;
            }
            let bytes = std::mem::size_of::<CharacterRecord>();
            self.push_stored(bytes, |frame| frame.characters.push(record));
        }
        for record in user {
            if !self.is_recording() {
                dropped += 1;
                continue;
            }
            let bytes = user_bytes(&record);
            self.push_stored(bytes, |frame| frame.user.push(record));
        }
        self.stats.dropped += dropped;
        self.publish();
    }

    fn publish(&mut self) {
        let Some(handle) = self.shared.clone() else {
            return;
        };
        let Some(capture) = self.capture.as_ref() else {
            return;
        };
        handle.follow(capture);
    }

    /// Sets the byte budget of the next capture (clamped up to [`MIN_CAP_BYTES`]).
    pub fn set_cap_bytes(&mut self, bytes: u64) {
        self.cap_bytes = bytes.max(MIN_CAP_BYTES);
    }

    /// The byte budget of the next capture.
    #[must_use]
    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    /// The state.
    #[must_use]
    pub fn state(&self) -> RecorderState {
        self.state
    }

    /// Whether frames are being captured.
    #[must_use]
    pub fn is_recording(&self) -> bool {
        self.state == RecorderState::Recording
    }

    /// The current or last capture.
    #[must_use]
    pub fn capture(&self) -> Option<&Capture> {
        self.capture.as_ref()
    }

    /// The counters.
    #[must_use]
    pub fn stats(&self) -> RecorderStats {
        self.stats
    }

    /// A status snapshot.
    #[must_use]
    pub fn status(&self) -> RecorderStatus {
        let capture = self.capture.as_ref();
        RecorderStatus {
            state: self.state,
            capture_id: capture.map(|c| c.id),
            channels: capture.map_or_else(RecordChannels::default, |c| c.channels),
            frames: capture.map_or(0, |c| c.frames.len()),
            segments: capture.map_or(0, |c| c.segments.len()),
            bytes: capture.map_or(0, |c| c.bytes),
            cap_bytes: capture.map_or(self.cap_bytes, |c| c.cap_bytes),
            step_range: capture
                .and_then(|c| c.segments.last())
                .map(|s| (s.first_step, s.last_step)),
            stats: self.stats,
        }
    }

    /// Whether a pushed record of `channel` would be kept: recording with the channel on.
    #[must_use]
    pub fn wants(&self, channel: fn(&RecordChannels) -> bool) -> bool {
        self.is_recording() && self.capture.as_ref().is_some_and(|c| channel(&c.channels))
    }

    /// Records a scene query; `build` runs only while recording with `queries` on.
    pub fn record_query_with(&mut self, build: impl FnOnce() -> QueryRecord) {
        if self.wants(|c| c.queries) {
            let record = build();
            let bytes = query_bytes(&record);
            self.push_extra(bytes, |f| f.queries.push(record));
        }
    }

    /// Records a character move; `build` runs only while recording with `characters` on.
    pub fn record_character_with(&mut self, build: impl FnOnce() -> CharacterRecord) {
        if self.wants(|c| c.characters) {
            let record = build();
            let bytes = std::mem::size_of::<CharacterRecord>();
            self.push_extra(bytes, |f| f.characters.push(record));
        }
    }

    /// Records a user draw; `build` runs only while recording with `user` on.
    pub fn draw_with(&mut self, build: impl FnOnce() -> UserDrawRecord) {
        if self.wants(|c| c.user) {
            let record = build();
            let bytes = user_bytes(&record);
            self.push_extra(bytes, |f| f.user.push(record));
        }
    }

    /// Records a user line.
    pub fn draw_line(&mut self, tag: &str, from: Vec3, to: Vec3, color: [f32; 4], entity: Option<Entity>) {
        self.draw_with(|| UserDrawRecord {
            tag: tag.to_owned(),
            color,
            entity,
            shape: UserShape::Line { from, to },
        });
    }

    /// Records a user arrow.
    pub fn draw_arrow(&mut self, tag: &str, from: Vec3, to: Vec3, color: [f32; 4], entity: Option<Entity>) {
        self.draw_with(|| UserDrawRecord {
            tag: tag.to_owned(),
            color,
            entity,
            shape: UserShape::Arrow { from, to },
        });
    }

    /// Records a user sphere.
    pub fn draw_sphere(
        &mut self,
        tag: &str,
        center: Vec3,
        radius: f32,
        color: [f32; 4],
        entity: Option<Entity>,
    ) {
        self.draw_with(|| UserDrawRecord {
            tag: tag.to_owned(),
            color,
            entity,
            shape: UserShape::Sphere { center, radius },
        });
    }

    /// Records a user box.
    pub fn draw_box(
        &mut self,
        tag: &str,
        center: Vec3,
        half_extents: Vec3,
        rotation: Quat,
        color: [f32; 4],
        entity: Option<Entity>,
    ) {
        self.draw_with(|| UserDrawRecord {
            tag: tag.to_owned(),
            color,
            entity,
            shape: UserShape::Box {
                center,
                half_extents,
                rotation,
            },
        });
    }

    /// Records a user text label.
    pub fn draw_text(&mut self, tag: &str, at: Vec3, text: &str, color: [f32; 4], entity: Option<Entity>) {
        self.draw_with(|| UserDrawRecord {
            tag: tag.to_owned(),
            color,
            entity,
            shape: UserShape::Text {
                at,
                text: text.to_owned(),
            },
        });
    }

    /// Adds a pushed record and publishes the mirror.
    fn push_extra(&mut self, bytes: usize, add: impl FnOnce(&mut StepFrame)) {
        self.push_stored(bytes, add);
        self.publish();
    }

    /// Adds a pushed record to the last captured frame (the world it saw is that step's), or to
    /// the pending frame before the first capture. A record that would cross the byte budget is
    /// dropped and stops the capture with `cap_reached`.
    fn push_stored(&mut self, bytes: usize, add: impl FnOnce(&mut StepFrame)) {
        let Some(cap_bytes) = self.capture.as_ref().map(|capture| capture.cap_bytes) else {
            self.stats.dropped += 1;
            return;
        };
        let has_frame = self
            .capture
            .as_ref()
            .is_some_and(|capture| !capture.frames.is_empty());
        if !has_frame {
            let next = self.pending.estimated_bytes().saturating_add(bytes as u64);
            if next > cap_bytes {
                self.stats.dropped += 1;
                let _ = self.stop_with(StopReason::CapReached);
                return;
            }
            add(&mut self.pending);
            return;
        }
        let over = self
            .capture
            .as_ref()
            .is_some_and(|capture| capture.bytes.saturating_add(bytes as u64) > capture.cap_bytes);
        if over {
            self.stats.dropped += 1;
            let _ = self.stop_with(StopReason::CapReached);
            return;
        }
        let Some(capture) = self.capture.as_mut() else {
            return;
        };
        if let Some(frame) = capture.frames.last_mut() {
            add(frame);
        }
        capture.bytes = capture.bytes.saturating_add(bytes as u64);
    }
}

/// Run condition: a [`PhysicsRecorder`] exists and is recording.
#[must_use]
pub fn recorder_capturing(recorder: Option<Res<PhysicsRecorder>>) -> bool {
    recorder.is_some_and(|r| r.is_recording())
}

/// Builds the frame of the world's current step for `channels`. Read-only over the world.
#[must_use]
pub fn capture_frame(
    world: &PhysicsWorld,
    channels: RecordChannels,
    dt: f32,
    joint_kinds: impl Fn(Entity) -> Option<RecordedJointKind>,
) -> StepFrame {
    let mut frame = StepFrame {
        step: world.step_count,
        dt,
        wall_secs: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64()),
        ..StepFrame::default()
    };
    if channels.bodies {
        frame.bodies.reserve(world.bodies.len());
        for (handle, rb) in world.bodies.iter() {
            let Some(entity) = world.entity_of_body_raw(handle) else {
                continue;
            };
            let (translation, rotation) = from_rapier_pose(rb.position());
            let kind = if rb.is_dynamic() {
                RecordedBodyKind::Dynamic
            } else if rb.is_kinematic() {
                RecordedBodyKind::Kinematic
            } else {
                RecordedBodyKind::Static
            };
            frame.bodies.push(BodyRecord {
                entity,
                kind,
                translation,
                rotation,
                linvel: from_rapier_vec3(rb.linvel()),
                angvel: from_rapier_vec3(rb.angvel()),
                sleeping: rb.is_sleeping(),
                mass: if rb.is_dynamic() { rb.mass() } else { 0.0 },
            });
        }
        // Arena slot reuse can reorder bodies; sort by entity bits for stable captures and seeks.
        frame.bodies.sort_by_key(|b| b.entity.to_bits());
    }
    let body_entity = |parent: Option<rapier3d::dynamics::RigidBodyHandle>| {
        parent.and_then(|h| world.entity_of_body_raw(h))
    };
    if channels.contacts {
        for pair in world.all_contact_pair_refs() {
            let Some((t, r)) = pair.collider1_pose(world) else {
                continue;
            };
            let parent = |handle| world.colliders.get(handle).and_then(|c| c.parent());
            let collider1 = world.entity_of_collider_raw(pair.collider1);
            let collider2 = world.entity_of_collider_raw(pair.collider2);
            let body1 = body_entity(parent(pair.collider1));
            let body2 = body_entity(parent(pair.collider2));
            for manifold in pair.manifolds() {
                for point in manifold.points() {
                    frame.contacts.push(ContactRecord {
                        collider1,
                        collider2,
                        body1,
                        body2,
                        point: t + quat_rotate(r, point.local_p1),
                        normal: manifold.normal,
                        distance: point.dist,
                        impulse: point.impulse,
                    });
                }
            }
        }
        frame.contacts.sort_by_key(|c| {
            (
                c.collider1.map(Entity::to_bits),
                c.collider2.map(Entity::to_bits),
                c.point.x.to_bits(),
                c.point.y.to_bits(),
                c.point.z.to_bits(),
            )
        });
    }
    if channels.joints {
        for (&entity, &handle) in &world.joint_handles {
            let Some(joint) = world.impulse_joints.get(handle) else {
                continue;
            };
            let (Some(a), Some(b)) = (world.bodies.get(joint.body1()), world.bodies.get(joint.body2()))
            else {
                continue;
            };
            let (ta, ra) = from_rapier_pose(a.position());
            let (tb, rb) = from_rapier_pose(b.position());
            let anchor1 = ta + quat_rotate(ra, from_rapier_vec3(joint.data.local_anchor1()));
            let anchor2 = tb + quat_rotate(rb, from_rapier_vec3(joint.data.local_anchor2()));
            // phys_v2 solves the joint in the core and never fills rapier's impulse array, so its
            // world-space impulses come from the backend; rapier reports its own joint-frame rows.
            let (linear_impulse, angular_impulse) =
                world.backend.joint_impulses(handle).unwrap_or_else(|| {
                    let i = joint.impulses;
                    (Vec3::new(i[0], i[1], i[2]), Vec3::new(i[3], i[4], i[5]))
                });
            frame.joints.push(JointRecord {
                entity,
                kind: joint_kinds(entity).unwrap_or(RecordedJointKind::Unknown),
                body1: world.entity_of_body_raw(joint.body1()),
                body2: world.entity_of_body_raw(joint.body2()),
                anchor1,
                anchor2,
                error: anchor1.distance(anchor2),
                linear_impulse,
                angular_impulse,
                broken: false,
            });
        }
        // Broken joints left the solver; they are listed so a scrub shows when they broke.
        for &entity in &world.broken_joints {
            if !frame.joints.iter().any(|j| j.entity == entity) {
                frame.joints.push(JointRecord {
                    entity,
                    kind: joint_kinds(entity).unwrap_or(RecordedJointKind::Unknown),
                    body1: None,
                    body2: None,
                    anchor1: Vec3::ZERO,
                    anchor2: Vec3::ZERO,
                    error: 0.0,
                    linear_impulse: Vec3::ZERO,
                    angular_impulse: Vec3::ZERO,
                    broken: true,
                });
            }
        }
        // Hash-map order differs per process: sort so two captures of one run compare equal.
        frame.joints.sort_by_key(|j| j.entity.to_bits());
    }
    if channels.broadphase {
        frame.broadphase.reserve(world.colliders.len());
        for (handle, collider) in world.colliders.iter() {
            let aabb = collider.compute_aabb();
            frame.broadphase.push(BroadphaseRecord {
                collider: world.entity_of_collider_raw(handle),
                min: from_rapier_vec3(aabb.mins),
                max: from_rapier_vec3(aabb.maxs),
            });
        }
        frame.broadphase.sort_by_key(|b| b.collider.map(Entity::to_bits));
    }
    frame
}

/// Appends the shape-table records of colliders that appeared or changed since the last call.
fn capture_shapes(world: &PhysicsWorld, cache: &mut BTreeMap<u64, ShapeKey>, out: &mut Vec<ShapeRecord>) {
    for (handle, collider) in world.colliders.iter() {
        let Some(entity) = world.entity_of_collider_raw(handle) else {
            continue;
        };
        let shape = collider.shape();
        let local = shape.compute_local_aabb();
        let pose = collider
            .position_wrt_parent()
            .unwrap_or_else(|| collider.position());
        let (local_translation, local_rotation) = from_rapier_pose(pose);
        let key = ShapeKey {
            body: collider.parent().and_then(|h| world.entity_of_body_raw(h)),
            shape_type: shape.shape_type() as u32,
            half_extents: from_rapier_vec3(local.half_extents()),
            local_translation,
            local_rotation,
            sensor: collider.is_sensor(),
        };
        if cache.get(&entity.to_bits()) == Some(&key) {
            continue;
        }
        cache.insert(entity.to_bits(), key);
        out.push(ShapeRecord {
            collider: entity,
            body: key.body,
            shape: format!("{:?}", shape.shape_type()),
            half_extents: key.half_extents,
            local_translation,
            local_rotation,
            sensor: key.sensor,
        });
    }
    out.sort_by_key(|s| s.collider.to_bits());
}

/// Captures the step that just ran (`FixedUpdate`, after [`PhysicsStep`](crate::PhysicsStep),
/// only while recording).
pub fn capture_physics_step(
    world: Option<Res<PhysicsWorld>>,
    fixed: Res<FixedTime>,
    joints: Query<&Joint>,
    inbox: Option<Res<CaptureInbox>>,
    mut recorder: ResMut<PhysicsRecorder>,
) {
    let _span = debug_span!(target: "regia_physics", "physics_record_capture").entered();
    let recorder = &mut *recorder;
    recorder.stats.captures += 1;
    let Some(world) = world else {
        return;
    };
    let Some(channels) = recorder.capture.as_ref().map(|c| c.channels) else {
        return;
    };
    let dt = fixed.step().as_secs_f32();
    let mut frame = capture_frame(&world, channels, dt, |e| {
        joints.get(e).ok().map(|j| RecordedJointKind::of(&j.kind))
    });
    if let Some(prev_wall) = recorder
        .capture
        .as_ref()
        .and_then(|c| c.frames.last())
        .map(|f| f.wall_secs)
        && frame.wall_secs < prev_wall
    {
        frame.wall_secs = prev_wall;
    }
    let restarted = recorder
        .capture
        .as_ref()
        .and_then(|c| c.segments.last())
        .is_some_and(|s| frame.step <= s.last_step);
    if restarted {
        // A new world: its colliders are new, so the whole table is written again.
        recorder.shape_cache.clear();
    }
    if channels.shapes {
        capture_shapes(&world, &mut recorder.shape_cache, &mut frame.shapes);
    }
    let pending = std::mem::take(&mut recorder.pending);
    frame.queries.extend(pending.queries);
    frame.characters.extend(pending.characters);
    frame.user.extend(pending.user);
    let accepted = {
        let Some(capture) = recorder.capture.as_mut() else {
            return;
        };
        capture.push_frame(frame)
    };
    if accepted {
        recorder.publish();
    } else {
        recorder.stop_with(StopReason::CapReached);
        if let Some(inbox) = inbox.as_deref() {
            inbox.sync_armed_flags(false, channels);
        }
    }
}

/// Adds the [`PhysicsRecorder`] resource and its capture system. Needs `PhysicsPlugin` for the
/// world it records; separate from it so apps that never record keep their `FixedUpdate` graph.
#[derive(Debug, Default, Clone, Copy)]
pub struct PhysicsRecorderPlugin;

impl Plugin for PhysicsRecorderPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<PhysicsRecorder>();
        app.init_resource::<CaptureInbox>();
        app.add_systems(
            FixedUpdate,
            (
                sync_inbox.after(crate::PhysicsStep).run_if(inbox_live),
                capture_physics_step.after(sync_inbox).run_if(recorder_capturing),
            ),
        );
    }
}

#[cfg(test)]
mod tests;
