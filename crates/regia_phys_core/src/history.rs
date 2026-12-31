// SPDX-License-Identifier: MPL-2.0
//! [`HitHistory`]: a time-indexed ring of past hit-volume poses for lag compensation, with no ECS
//! (ADR-14330).
//!
//! A server checks a shot against where the targets were when the shooter fired, not where they are
//! now. Each tick the game records the poses it wants rewound ([`HitHistory::record`]); a shot asks
//! for the pose at the shooter's view time ([`HitHistory::window_for`]) and casts against it
//! ([`HitHistory::raycast`]).
//!
//! - **What is recorded is the game's choice.** A [`HitSample`] is an entity id, its pose and its hit
//!   volumes ([`HitPart`]: a sphere, capsule or box with a local offset and a game tag such as "head").
//!   The ring length and the per-tick ceilings are [`HitHistorySettings`].
//! - **Rollback-safe.** Recording a tick at or before the newest one drops that tick and every later
//!   one first, so a rollback that re-simulates ticks 100..112 rewrites exactly those frames.
//! - **Time.** A [`HitTime`] is a tick plus a fraction in `[0, 1)`. Fraction 0 reads that tick's
//!   frame alone; otherwise the poses blend toward the next tick's frame (positions linearly, rotations
//!   by normalized linear interpolation on the short arc, no trigonometry). An entity missing from the
//!   next frame holds its pose; one only in the next frame is absent (it did not exist yet).
//! - **Queries.** Ray against sphere, capsule and oriented box from the closed forms in Ericson,
//!   *Real-Time Collision Detection* (2005), §§ 5.3.2, 5.3.3 and 5.3.7. The nearest hit wins; equal
//!   distances go to the lower entity id, then the lower part index. Convex hulls are not a saved
//!   volume: [`HitWindow::cast_hulls`] tests caller-supplied plane slabs at the rewound pose, with
//!   the same entry rule as a projectile swept sphere. The saved part kinds stay sphere, capsule
//!   and box.
//! - **Hit bits.** [`HitHistory::set_hit_bits`] stores one `u32` per entity per tick beside the
//!   poses (4 bytes per entry, server memory only). [`HitHistory::raycast_bits`] and
//!   [`HitWindow::raycast_bits`] pass that word, from the tick nearest the query time, to the
//!   filter. [`HitHistory::raycast`] still filters by id alone. The words are not part of
//!   [`DetState`] or [`StateHash`].
//! - **Saved only on request.** [`HitHistory`] implements [`DetState`] and [`StateHash`], but nothing
//!   saves it unless the game writes it into its container ([`crate::container`]): it is part of the
//!   simulation state only for a game whose hit results feed back into the simulation.
//!
//! The ring retains its frame vectors and one replacement frame. Once those vectors are warm for
//! the recorded entity and part counts, recording reuses them without allocating.
//!
//! ```
//! use regia_phys_core::history::{HitHistory, HitHistorySettings, HitPart, HitRay, HitSample, HitTime, HitVolume};
//! use regia_phys_core::linalg::Transform;
//! use regia_phys_core::Vec3;
//!
//! let mut h = HitHistory::new(HitHistorySettings::default()).unwrap();
//! let body = [HitPart::new(HitVolume::Sphere { radius: 0.5 }, 1)];
//! for tick in 0..4u64 {
//!     let pose = Transform::from_translation(Vec3::new(tick as f32, 0.0, 10.0));
//!     h.record(tick, &[HitSample { id: 7, pose, parts: &body }]).unwrap();
//! }
//! let ray = HitRay::new(Vec3::new(1.5, 0.0, 0.0), Vec3::Z, 100.0).unwrap();
//! let hit = h.raycast(HitTime::new(1, 0.5).unwrap(), ray, |_| true).unwrap().unwrap();
//! assert_eq!((hit.id, hit.tag), (7, 1));
//! assert!((hit.distance - 9.5).abs() < 1e-5);
//! ```

use std::collections::VecDeque;
use std::fmt;

use crate::float::{det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::sqrt;
use crate::query::sphere_entry::{swept_sphere_misses_bound, swept_sphere_planes_posed};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// The pose and vector types a [`HitSample`] and a [`HitRay`] are built from.
pub use crate::linalg::{Quaternion, Transform, Vec3};

/// Squared direction lengths at or below this are refused by [`HitRay::new`]; slab components
/// smaller than this count as parallel.
const PARALLEL_EPS: f32 = 1.0e-12;

/// Bounds squared geometry arithmetic below overflow, even after composing two transforms.
const MAX_HIT_SCALAR: f32 = 1.0e9;

/// Tolerance on squared quaternion or ray-direction length around one.
const UNIT_TOLERANCE: f32 = 1.0e-3;

fn scalar_is_valid(v: f32) -> bool {
    v.is_finite() && v.abs() <= MAX_HIT_SCALAR
}

fn vec_is_valid(v: Vec3) -> bool {
    scalar_is_valid(v.x) && scalar_is_valid(v.y) && scalar_is_valid(v.z)
}

/// Ring and ceiling settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitHistorySettings {
    /// Ticks kept (the oldest is dropped past this). At least 2, at most 65 536.
    pub capacity_ticks: u32,
    /// Most entities one tick records. At least 1, at most 1 048 576.
    pub max_entities: u32,
    /// Most parts one entity records. At least 1, at most 256.
    pub max_parts_per_entity: u32,
}

impl Default for HitHistorySettings {
    /// One second at 60 Hz, 1024 entities, 16 parts each.
    fn default() -> Self {
        Self {
            capacity_ticks: 60,
            max_entities: 1024,
            max_parts_per_entity: 16,
        }
    }
}

impl HitHistorySettings {
    fn validate(self) -> Result<Self, HitHistoryError> {
        let ok = (2..=65_536).contains(&self.capacity_ticks)
            && (1..=1 << 20).contains(&self.max_entities)
            && (1..=256).contains(&self.max_parts_per_entity);
        if ok {
            Ok(self)
        } else {
            Err(HitHistoryError::BadSettings)
        }
    }
}

/// The shape of a hit volume, in metres, centred on its part's offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitVolume {
    /// A sphere.
    Sphere {
        /// Radius.
        radius: f32,
    },
    /// A capsule along its local Y axis.
    Capsule {
        /// Radius.
        radius: f32,
        /// Half the distance between the cap centres (0 is a sphere).
        half_height: f32,
    },
    /// An oriented box.
    Box {
        /// Half the size along each local axis.
        half_extents: Vec3,
    },
}

impl HitVolume {
    /// Whether every size is finite, at most `1e9` meters and positive (`half_height` may be 0).
    pub fn is_valid(&self) -> bool {
        let pos = |v: f32| scalar_is_valid(v) && v > 0.0;
        match *self {
            Self::Sphere { radius } => pos(radius),
            Self::Capsule { radius, half_height } => {
                pos(radius) && scalar_is_valid(half_height) && half_height >= 0.0
            }
            Self::Box { half_extents } => pos(half_extents.x) && pos(half_extents.y) && pos(half_extents.z),
        }
    }

    const fn kind(&self) -> u8 {
        match self {
            Self::Sphere { .. } => 0,
            Self::Capsule { .. } => 1,
            Self::Box { .. } => 2,
        }
    }
}

/// One hit volume of an entity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitPart {
    /// The volume.
    pub volume: HitVolume,
    /// Placement relative to the entity's pose.
    pub offset: Transform,
    /// The game's label, returned with hits (a body region, a weak spot).
    pub tag: u32,
}

impl HitPart {
    /// A part centred on the entity.
    pub const fn new(volume: HitVolume, tag: u32) -> Self {
        Self {
            volume,
            offset: Transform::IDENTITY,
            tag,
        }
    }

    /// The same part placed at `offset`.
    #[must_use]
    pub const fn at(mut self, offset: Transform) -> Self {
        self.offset = offset;
        self
    }

    /// Whether the volume and offset are safe for queries: coordinates and sizes have magnitude
    /// at most `1e9`, and the rotation's squared length differs from one by at most `1e-3`.
    pub fn is_valid(&self) -> bool {
        self.volume.is_valid() && transform_is_valid(self.offset)
    }
}

/// What the game records for one entity at one tick.
#[derive(Debug, Clone, Copy)]
pub struct HitSample<'a> {
    /// The entity's id (any stable `u64`; a tick's frame is kept in ascending id order).
    pub id: u64,
    /// The entity's pose.
    pub pose: Transform,
    /// Its hit volumes, posed relative to `pose`.
    pub parts: &'a [HitPart],
}

/// A point in history: `tick + frac` ticks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitTime {
    /// The tick.
    pub tick: u64,
    /// The fraction of the way to `tick + 1`, in `[0, 1)`.
    pub frac: f32,
}

impl HitTime {
    /// A time; `None` unless `frac` is finite and in `[0, 1)`.
    pub fn new(tick: u64, frac: f32) -> Option<Self> {
        (0.0..1.0).contains(&frac).then_some(Self { tick, frac })
    }

    /// Exactly `tick`.
    pub const fn at(tick: u64) -> Self {
        Self { tick, frac: 0.0 }
    }
}

/// A ray with a unit direction and a length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitRay {
    /// The start.
    pub origin: Vec3,
    /// The unit direction.
    pub dir: Vec3,
    /// The longest hit distance.
    pub max_distance: f32,
}

impl HitRay {
    /// A ray from `origin` along `dir` (normalized here) up to `max_distance`; `None` for a zero or
    /// non-finite direction, origin coordinates outside `[-1e9, 1e9]`, or a negative or non-finite length.
    pub fn new(origin: Vec3, dir: Vec3, max_distance: f32) -> Option<Self> {
        let ok = vec_is_valid(origin) && dir.is_finite() && max_distance.is_finite() && max_distance >= 0.0;
        if !ok {
            return None;
        }
        let length_squared = dir.length_squared();
        if length_squared <= PARALLEL_EPS {
            return None;
        }
        let dir = if length_squared.is_finite() {
            dir.normalize()
        } else {
            // Divide components before squaring so a finite, long direction cannot overflow.
            let scale = det_max(dir.x.abs(), det_max(dir.y.abs(), dir.z.abs()));
            Vec3::new(dir.x / scale, dir.y / scale, dir.z / scale).normalize()
        };
        Some(Self {
            origin,
            dir,
            max_distance,
        })
    }
}

/// The nearest hit of a [`HitHistory::raycast`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitResult {
    /// The entity hit.
    pub id: u64,
    /// The index of the part hit in the entity's recorded parts.
    pub part: u32,
    /// The part's tag.
    pub tag: u32,
    /// Distance along the ray (0 when the ray starts inside the part).
    pub distance: f32,
    /// The hit point.
    pub point: Vec3,
    /// The outward surface normal at the hit (the reversed ray direction when it starts inside).
    pub normal: Vec3,
    /// Game-defined hit bits at the rewound time (nearest tick; an entity missing from the later
    /// frame keeps the earlier word). 0 until [`HitHistory::set_hit_bits`].
    pub bits: u32,
}

/// Why a history call failed. Each variant has a stable code ([`HitHistoryError::code`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitHistoryError {
    /// A setting is out of range. Code `bad_settings`.
    BadSettings,
    /// Nothing is recorded. Code `empty`.
    Empty,
    /// The fraction is not finite or outside `[0, 1)`. Code `bad_time`.
    BadTime,
    /// The time is before the oldest frame kept. Code `too_old`.
    TooOld {
        /// The oldest tick kept.
        oldest: u64,
    },
    /// The time needs a frame after the newest one. Code `in_future`.
    InFuture {
        /// The newest tick kept.
        newest: u64,
    },
    /// The ring has no frame for a tick the time needs (the game skipped recording it). Code
    /// `missing_tick`.
    MissingTick {
        /// The tick.
        tick: u64,
    },
    /// Two samples of one tick share an id. Code `duplicate_id`.
    DuplicateId {
        /// The id.
        id: u64,
    },
    /// A tick has more entities than `max_entities`, or an entity more parts than
    /// `max_parts_per_entity`. Code `too_many`.
    TooMany,
    /// A pose or part is outside its safe range, a rotation is not unit length or a volume size
    /// is not positive. Code `invalid_sample`.
    InvalidSample {
        /// The entity.
        id: u64,
    },
}

impl HitHistoryError {
    /// Stable lowercase code: `bad_settings`, `bad_time`, `empty`, `too_old`, `in_future`, `missing_tick`,
    /// `duplicate_id`, `too_many` or `invalid_sample`.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::BadSettings => "bad_settings",
            Self::Empty => "empty",
            Self::BadTime => "bad_time",
            Self::TooOld { .. } => "too_old",
            Self::InFuture { .. } => "in_future",
            Self::MissingTick { .. } => "missing_tick",
            Self::DuplicateId { .. } => "duplicate_id",
            Self::TooMany => "too_many",
            Self::InvalidSample { .. } => "invalid_sample",
        }
    }
}

impl fmt::Display for HitHistoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadSettings => f.write_str("bad_settings: a hit history setting is out of range"),
            Self::Empty => f.write_str("empty: no tick is recorded"),
            Self::BadTime => f.write_str("bad_time: history fraction must be finite and in [0, 1)"),
            Self::TooOld { oldest } => write!(f, "too_old: the oldest recorded tick is {oldest}"),
            Self::InFuture { newest } => write!(f, "in_future: the newest recorded tick is {newest}"),
            Self::MissingTick { tick } => write!(f, "missing_tick: tick {tick} was not recorded"),
            Self::DuplicateId { id } => write!(f, "duplicate_id: entity {id} appears twice in one tick"),
            Self::TooMany => f.write_str("too_many: a tick is over max_entities or max_parts_per_entity"),
            Self::InvalidSample { id } => {
                write!(f, "invalid_sample: entity {id} has an invalid pose or volume")
            }
        }
    }
}

impl std::error::Error for HitHistoryError {}

/// One entity in a frame: its pose and its range in the frame's parts.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Entry {
    id: u64,
    pose: Transform,
    first_part: u32,
    part_count: u32,
}

/// One recorded tick.
#[derive(Debug, Clone, Default, PartialEq)]
struct Frame {
    tick: u64,
    entries: Vec<Entry>,
    parts: Vec<HitPart>,
    /// One word per entry, same order. Not written by [`DetState`] and not mixed into [`StateHash`].
    bits: Vec<u32>,
}

impl Frame {
    fn entry(&self, id: u64) -> Option<&Entry> {
        self.entries
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .map(|i| &self.entries[i])
    }

    fn parts_of(&self, e: &Entry) -> &[HitPart] {
        let start = e.first_part as usize;
        &self.parts[start..start + e.part_count as usize]
    }

    /// The recorded word for `id`, if that id is in this frame.
    fn word(&self, id: u64) -> Option<u32> {
        let i = self.entries.binary_search_by_key(&id, |e| e.id).ok()?;
        Some(self.bits.get(i).copied().unwrap_or(0))
    }
}

/// The ring of recorded ticks. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct HitHistory {
    settings: HitHistorySettings,
    frames: VecDeque<Frame>,
    spare: Vec<Frame>,
}

impl PartialEq for HitHistory {
    /// Equal settings and frames; the spare vectors kept for reuse do not count.
    fn eq(&self, other: &Self) -> bool {
        self.settings == other.settings && self.frames == other.frames
    }
}

impl HitHistory {
    /// An empty history; `bad_settings` when a setting is out of range.
    pub fn new(settings: HitHistorySettings) -> Result<Self, HitHistoryError> {
        Ok(Self {
            settings: settings.validate()?,
            frames: VecDeque::new(),
            spare: Vec::new(),
        })
    }

    /// The settings.
    pub const fn settings(&self) -> HitHistorySettings {
        self.settings
    }

    /// Ticks held.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether nothing is recorded.
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The oldest tick held.
    pub fn oldest(&self) -> Option<u64> {
        self.frames.front().map(|f| f.tick)
    }

    /// The newest tick held.
    pub fn newest(&self) -> Option<u64> {
        self.frames.back().map(|f| f.tick)
    }

    /// The ticks held, oldest first.
    pub fn ticks(&self) -> impl Iterator<Item = u64> + '_ {
        self.frames.iter().map(|f| f.tick)
    }

    /// Drop every frame (the vectors are kept for reuse).
    pub fn clear(&mut self) {
        while let Some(f) = self.frames.pop_back() {
            self.spare.push(f);
        }
    }

    /// Drop every frame at or after `tick` (a rollback to `tick` before re-simulating it).
    pub fn rewind_to(&mut self, tick: u64) {
        while self.frames.back().is_some_and(|f| f.tick >= tick) {
            if let Some(f) = self.frames.pop_back() {
                self.spare.push(f);
            }
        }
    }

    /// Record `samples` as tick `tick`. A tick at or before the newest first drops that tick and
    /// every later one ([`HitHistory::rewind_to`]); past `capacity_ticks` the oldest frame is dropped.
    /// Samples may come in any order; the frame keeps them by ascending id. On error nothing changes.
    pub fn record(&mut self, tick: u64, samples: &[HitSample<'_>]) -> Result<(), HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_record", tick, samples = samples.len()).entered();
        let s = self.settings;
        if samples.len() > s.max_entities as usize {
            return Err(HitHistoryError::TooMany);
        }
        for sample in samples {
            if sample.parts.len() > s.max_parts_per_entity as usize {
                return Err(HitHistoryError::TooMany);
            }
            if !transform_is_valid(sample.pose) || !sample.parts.iter().all(HitPart::is_valid) {
                return Err(HitHistoryError::InvalidSample { id: sample.id });
            }
        }
        let mut frame = self.spare.pop().unwrap_or_default();
        frame.tick = tick;
        frame.entries.clear();
        frame.parts.clear();
        frame.bits.clear();
        // `first_part` holds the sample index until the entries are sorted; the parts are then
        // packed in id order so a frame's layout depends only on its content (a loaded frame
        // compares equal to the recorded one).
        for (i, sample) in samples.iter().enumerate() {
            frame.entries.push(Entry {
                id: sample.id,
                pose: sample.pose,
                first_part: i as u32,
                part_count: sample.parts.len() as u32,
            });
        }
        frame.entries.sort_unstable_by_key(|e| e.id);
        if let Some(pair) = frame.entries.windows(2).find(|p| p[0].id == p[1].id) {
            let id = pair[0].id;
            self.spare.push(frame);
            return Err(HitHistoryError::DuplicateId { id });
        }
        for e in &mut frame.entries {
            let parts = samples.get(e.first_part as usize).map_or(&[][..], |s| s.parts);
            e.first_part = frame.parts.len() as u32;
            frame.parts.extend_from_slice(parts);
        }
        frame.bits.resize(frame.entries.len(), 0);
        // Capacity equals length, so the bit vector is 4 bytes per recorded entry.
        frame.bits.shrink_to_fit();
        self.rewind_to(tick);
        while self.frames.len() >= s.capacity_ticks as usize {
            if let Some(old) = self.frames.pop_front() {
                self.spare.push(old);
            }
        }
        self.frames.push_back(frame);
        Ok(())
    }

    /// Writes game-defined hit bits for entities already recorded on `tick`.
    ///
    /// Unknown ids are ignored. `missing_tick` when that tick is not in the ring. A later
    /// [`Self::record`] of the same tick replaces the frame and clears the words back to 0.
    /// The words are server memory: [`DetState`] does not write them and [`StateHash`] ignores them.
    pub fn set_hit_bits(&mut self, tick: u64, rows: &[(u64, u32)]) -> Result<(), HitHistoryError> {
        let frame = self
            .frame_mut(tick)
            .ok_or(HitHistoryError::MissingTick { tick })?;
        for &(id, word) in rows {
            if let Ok(i) = frame.entries.binary_search_by_key(&id, |e| e.id)
                && let Some(slot) = frame.bits.get_mut(i)
            {
                *slot = word;
            }
        }
        Ok(())
    }

    /// Bytes of recorded hit-bit words: 4 per entry. Spare frames kept for reuse are not counted.
    pub fn hit_bits_bytes(&self) -> usize {
        self.frames
            .iter()
            .map(|f| f.bits.capacity() * std::mem::size_of::<u32>())
            .sum()
    }

    fn frame(&self, tick: u64) -> Option<&Frame> {
        let first = self.frames.front()?.tick;
        let guess = usize::try_from(tick.checked_sub(first)?).ok()?;
        // Ticks ascend but may have gaps: the frame for `tick` is at or before index `tick - first`.
        if let Some(f) = self.frames.get(guess).filter(|f| f.tick == tick) {
            return Some(f);
        }
        let (a, b) = self.frames.as_slices();
        let find = |s: &[Frame]| s.binary_search_by_key(&tick, |f| f.tick).ok();
        find(a).map(|i| &a[i]).or_else(|| find(b).map(|i| &b[i]))
    }

    fn frame_mut(&mut self, tick: u64) -> Option<&mut Frame> {
        let first = self.frames.front()?.tick;
        let guess = usize::try_from(tick.checked_sub(first)?).ok()?;
        if self.frames.get(guess).is_some_and(|f| f.tick == tick) {
            return self.frames.get_mut(guess);
        }
        self.frames.iter_mut().find(|f| f.tick == tick)
    }

    /// The frames bracketing `time`: `too_old`, `in_future`, `missing_tick` or `empty` when the ring
    /// cannot answer it; `bad_time` when the fraction is outside `[0, 1)`.
    pub fn window_for(&self, time: HitTime) -> Result<HitWindow<'_>, HitHistoryError> {
        if !(0.0..1.0).contains(&time.frac) {
            return Err(HitHistoryError::BadTime);
        }
        let (Some(oldest), Some(newest)) = (self.oldest(), self.newest()) else {
            return Err(HitHistoryError::Empty);
        };
        if time.tick < oldest {
            return Err(HitHistoryError::TooOld { oldest });
        }
        let blend = time.frac > 0.0;
        if time.tick > newest || (blend && time.tick >= newest) {
            return Err(HitHistoryError::InFuture { newest });
        }
        let a = self
            .frame(time.tick)
            .ok_or(HitHistoryError::MissingTick { tick: time.tick })?;
        let b = if blend {
            let next = time.tick + 1;
            Some(
                self.frame(next)
                    .ok_or(HitHistoryError::MissingTick { tick: next })?,
            )
        } else {
            None
        };
        Ok(HitWindow {
            a,
            b,
            frac: time.frac,
        })
    }

    /// The nearest hit of `ray` against every entity `filter` accepts, posed at `time`.
    pub fn raycast(
        &self,
        time: HitTime,
        ray: HitRay,
        filter: impl FnMut(u64) -> bool,
    ) -> Result<Option<HitResult>, HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_raycast", tick = time.tick).entered();
        Ok(self.window_for(time)?.raycast(ray, filter))
    }

    /// [`Self::raycast`] whose filter also sees the recorded bits at `time`.
    pub fn raycast_bits(
        &self,
        time: HitTime,
        ray: HitRay,
        filter: impl FnMut(u64, u32) -> bool,
    ) -> Result<Option<HitResult>, HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_raycast_bits", tick = time.tick).entered();
        Ok(self.window_for(time)?.raycast_bits(ray, filter))
    }

    /// Swept-sphere cast of `hulls` at `time`. See [`HitWindow::cast_hulls`].
    pub fn cast_hulls(
        &self,
        time: HitTime,
        from: Vec3,
        to: Vec3,
        radius: f32,
        hulls: &[HistoryHull<'_>],
        filter: impl FnMut(u64) -> bool,
    ) -> Result<Option<HitResult>, HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_cast_hulls", tick = time.tick).entered();
        Ok(self.window_for(time)?.cast_hulls(from, to, radius, hulls, filter))
    }

    /// Radius-0 cast of `hulls` along `ray` at `time`. See [`HitWindow::raycast_hulls`].
    pub fn raycast_hulls(
        &self,
        time: HitTime,
        ray: HitRay,
        hulls: &[HistoryHull<'_>],
        filter: impl FnMut(u64) -> bool,
    ) -> Result<Option<HitResult>, HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_raycast_hulls", tick = time.tick).entered();
        Ok(self.window_for(time)?.raycast_hulls(ray, hulls, filter))
    }

    /// The nearest hit of `ray` against `targets`, each entity posed at its own time.
    ///
    /// A client shows each replicated target at the time of the samples it holds for it: most at
    /// the shared playback time, but a target whose newest update was lost or deferred is held at
    /// that update's tick. A shot carries the view time of each target it may hit, and this rewinds
    /// every one to the pose the shooter saw, rotation included. Each target is found by binary
    /// search in its own window, so the cost grows with `targets`, not with the frame's entity
    /// count. A target not recorded at its time is skipped; a target whose time the ring cannot
    /// answer is skipped too, and the first such error is returned only when no target could be
    /// posed. Equal distances keep the earlier target in `targets`. Invalid rays return `Ok(None)`.
    ///
    /// The times are taken as given and only checked against the ring. When they come from a
    /// client, bound each one to the shot's rewind window first: otherwise a modified client can
    /// pick, per target, the tick at which that target crossed the ray.
    pub fn raycast_targets(
        &self,
        ray: HitRay,
        targets: &[(u64, HitTime)],
    ) -> Result<Option<HitResult>, HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_raycast_targets", targets = targets.len()).entered();
        if !ray_is_valid(ray) {
            return Ok(None);
        }
        let mut best: Option<HitResult> = None;
        let mut first_error = None;
        let mut posed_any = false;
        for &(id, time) in targets {
            let window = match self.window_for(time) {
                Ok(w) => w,
                Err(e) => {
                    first_error.get_or_insert(e);
                    continue;
                }
            };
            posed_any = true;
            let Ok(idx) = window.a.entries.binary_search_by_key(&id, |e| e.id) else {
                continue;
            };
            let e = &window.a.entries[idx];
            let bits = nearest_word(window.a, window.b, window.frac, idx, id);
            if let Some(hit) = window.ray_entry(e, bits, ray, best.map(|b| b.distance)) {
                best = Some(hit);
            }
        }
        match first_error {
            Some(e) if !posed_any => Err(e),
            _ => Ok(best),
        }
    }

    /// [`HitHistory::raycast`] for ids with no hull, and [`HitWindow::raycast_hulls`] for ids that
    /// have one. See [`HitWindow::raycast_consistent`].
    pub fn raycast_consistent(
        &self,
        time: HitTime,
        ray: HitRay,
        hulls: &[HistoryHull<'_>],
        filter: impl FnMut(u64) -> bool,
    ) -> Result<Option<HitResult>, HitHistoryError> {
        let _span = tracing::trace_span!("hit_history_raycast_consistent", tick = time.tick).entered();
        Ok(self.window_for(time)?.raycast_consistent(ray, hulls, filter))
    }
}

/// One convex part supplied beside a [`HitHistory`], not stored in the ring.
///
/// `planes` are in the frame of `offset`, which is local to the entity pose. `bound_centre` is in
/// that same frame. A negative `bound_radius` disables the bounding-sphere reject. The saved
/// history does not grow a hull volume kind: a game that recorded only a bounding sphere for a
/// hull still hits that sphere from [`HitHistory::raycast`], and uses this slab for the hull.
#[derive(Clone, Copy, Debug)]
pub struct HistoryHull<'a> {
    /// Entity id, matched against the recorded frame.
    pub id: u64,
    /// Part index reported on the hit. Not an index into the recorded [`HitPart`] list.
    pub part: u32,
    /// Tag reported on the hit.
    pub tag: u32,
    /// Local pose of the planes relative to the entity pose at the query time.
    pub offset: Transform,
    /// Outward planes `[nx, ny, nz, w]`, unit normals, solid `n · p <= w`.
    pub planes: &'a [[f32; 4]],
    /// Bounding-sphere centre in the plane frame. Used only to reject a definite miss.
    pub bound_centre: Vec3,
    /// Bounding-sphere radius. Negative skips the reject.
    pub bound_radius: f32,
}

/// The poses at one [`HitTime`], borrowed from the ring.
#[derive(Debug, Clone, Copy)]
pub struct HitWindow<'a> {
    a: &'a Frame,
    b: Option<&'a Frame>,
    frac: f32,
}

impl<'a> HitWindow<'a> {
    /// The tick at or before the time.
    pub fn tick(&self) -> u64 {
        self.a.tick
    }

    /// The blend toward the next tick (0 when the time is exactly a tick).
    pub const fn frac(&self) -> f32 {
        self.frac
    }

    /// The number of entities posed.
    pub fn len(&self) -> usize {
        self.a.entries.len()
    }

    /// Whether no entity is posed.
    pub fn is_empty(&self) -> bool {
        self.a.entries.is_empty()
    }

    fn posed(&self, e: &Entry) -> Transform {
        match self.b.and_then(|b| b.entry(e.id)) {
            Some(next) => blend(e.pose, next.pose, self.frac),
            None => e.pose,
        }
    }

    /// Each entity's id and pose at the time, by ascending id.
    pub fn poses(&self) -> impl Iterator<Item = (u64, Transform)> + '_ {
        self.a.entries.iter().map(|e| (e.id, self.posed(e)))
    }

    /// Entity `id`'s pose and parts at the time, if it was recorded.
    pub fn entity(&self, id: u64) -> Option<(Transform, &'a [HitPart])> {
        let e = self.a.entry(id)?;
        Some((self.posed(e), self.a.parts_of(e)))
    }

    /// Recorded hit bits of entity `id` at this time, if it was recorded on the earlier tick.
    ///
    /// The word is the nearer tick's: a fraction above one half uses the later frame when the
    /// entity is in it, otherwise the earlier word. An entity missing from the later frame keeps
    /// the earlier word, the same rule as a held pose.
    pub fn hit_bits(&self, id: u64) -> Option<u32> {
        let index = self.a.entries.binary_search_by_key(&id, |e| e.id).ok()?;
        Some(nearest_word(self.a, self.b, self.frac, index, id))
    }

    /// The nearest hit of `ray` against every entity `filter` accepts.
    /// Invalid rays (including non-unit directions supplied through public fields) return `None`.
    pub fn raycast(&self, ray: HitRay, mut filter: impl FnMut(u64) -> bool) -> Option<HitResult> {
        self.raycast_bits(ray, |id, _bits| filter(id))
    }

    /// The nearest hit of `ray`. `filter` receives the entity id and the recorded bits at this
    /// time. Returning false skips that entity, so the ray can hit what is behind it.
    ///
    /// Invalid rays (including non-unit directions supplied through public fields) return `None`.
    pub fn raycast_bits(&self, ray: HitRay, mut filter: impl FnMut(u64, u32) -> bool) -> Option<HitResult> {
        let _span = tracing::trace_span!(
            "hit_window_raycast",
            tick = self.a.tick,
            entities = self.a.entries.len()
        )
        .entered();
        if !ray_is_valid(ray) {
            return None;
        }
        let mut best: Option<HitResult> = None;
        let mut i = 0;
        while i < self.a.entries.len() {
            let id = self.a.entries[i].id;
            let bits = nearest_word(self.a, self.b, self.frac, i, id);
            if !filter(id, bits) {
                i += 1;
                continue;
            }
            let e = &self.a.entries[i];
            if let Some(hit) = self.ray_entry(e, bits, ray, best.map(|b| b.distance)) {
                best = Some(hit);
            }
            i += 1;
        }
        best
    }

    /// The nearest hit of a valid `ray` on entry `e`'s parts posed at this window's time, nearer
    /// than `nearer_than` when given.
    fn ray_entry(&self, e: &Entry, bits: u32, ray: HitRay, nearer_than: Option<f32>) -> Option<HitResult> {
        let pose = self.posed(e);
        let mut best: Option<HitResult> = None;
        for (i, part) in self.a.parts_of(e).iter().enumerate() {
            let world = compose(pose, part.offset);
            let Some((t, normal)) = ray_part(world, part.volume, ray) else {
                continue;
            };
            let bar = best.map(|b| b.distance).or(nearer_than);
            if t > ray.max_distance || bar.is_some_and(|d| t >= d) {
                continue;
            }
            best = Some(HitResult {
                id: e.id,
                part: i as u32,
                tag: part.tag,
                distance: t,
                point: ray.origin + ray.dir.scale(t),
                normal,
                bits,
            });
        }
        best
    }

    /// Swept sphere of radius `radius` from `from` to `to` against `hulls`.
    ///
    /// `filter` runs once per entity in this window. A hull whose id is absent is skipped.
    /// Distance is `t * |to - from|` metres and the point is the sphere centre at contact. Equal
    /// distances keep the lower entity id, then the earlier hull of that id in `hulls`. A sphere
    /// that already overlaps reports distance 0 and the nearest face only when the motion goes
    /// into that face; moving out, or not moving, is a miss. Non-finite inputs or a negative
    /// radius return `None`.
    pub fn cast_hulls(
        &self,
        from: Vec3,
        to: Vec3,
        radius: f32,
        hulls: &[HistoryHull<'_>],
        mut filter: impl FnMut(u64) -> bool,
    ) -> Option<HitResult> {
        let _span =
            tracing::trace_span!("hit_window_cast_hulls", tick = self.a.tick, hulls = hulls.len()).entered();
        if !vec_is_valid(from) || !vec_is_valid(to) || !radius.is_finite() || radius < 0.0 {
            return None;
        }
        let translation = to - from;
        let span = translation.length();
        let mut best: Option<HitResult> = None;
        let mut i = 0;
        while i < self.a.entries.len() {
            let id = self.a.entries[i].id;
            if !filter(id) {
                i += 1;
                continue;
            }
            let bits = nearest_word(self.a, self.b, self.frac, i, id);
            let e = &self.a.entries[i];
            let pose = self.posed(e);
            for hull in hulls.iter().filter(|h| h.id == e.id) {
                let Some((t, normal)) = hull_contact(pose, hull, from, translation, radius) else {
                    continue;
                };
                let distance = t * span;
                if !distance.is_finite() || best.is_some_and(|b| distance >= b.distance) {
                    continue;
                }
                best = Some(HitResult {
                    id: hull.id,
                    part: hull.part,
                    tag: hull.tag,
                    distance,
                    point: from + translation.scale(t),
                    normal,
                    bits,
                });
            }
            i += 1;
        }
        best
    }

    /// Radius-0 cast of `hulls` along `ray`.
    ///
    /// Uses the same validity checks as [`Self::raycast`]. Distance is `t * ray.max_distance`.
    /// A start inside the solid uses the nearest-face rule of [`Self::cast_hulls`], not the
    /// reversed ray direction [`Self::raycast`] reports for a recorded sphere, capsule or box.
    pub fn raycast_hulls(
        &self,
        ray: HitRay,
        hulls: &[HistoryHull<'_>],
        filter: impl FnMut(u64) -> bool,
    ) -> Option<HitResult> {
        let _span = tracing::trace_span!(
            "hit_window_raycast_hulls",
            tick = self.a.tick,
            hulls = hulls.len()
        )
        .entered();
        self.cast_ray_hulls(ray, hulls, filter, false)
    }

    /// [`Self::raycast`] for entities with no entry in `hulls`, and the hull slab for the rest.
    ///
    /// An empty `hulls` calls [`Self::raycast`] and matches it. When an id appears in `hulls`,
    /// that id's recorded parts are not tested, so a saved bounding sphere cannot fill a gap
    /// between the planes. `filter` still runs once per window entity. Equal distance keeps the
    /// lower id, then the earlier part.
    pub fn raycast_consistent(
        &self,
        ray: HitRay,
        hulls: &[HistoryHull<'_>],
        mut filter: impl FnMut(u64) -> bool,
    ) -> Option<HitResult> {
        let _span = tracing::trace_span!(
            "hit_window_raycast_consistent",
            tick = self.a.tick,
            hulls = hulls.len()
        )
        .entered();
        if hulls.is_empty() {
            return self.raycast(ray, filter);
        }
        self.cast_ray_hulls(ray, hulls, &mut filter, true)
    }

    /// Shared ray path. `recorded` also tests saved parts of ids that have no hull.
    fn cast_ray_hulls(
        &self,
        ray: HitRay,
        hulls: &[HistoryHull<'_>],
        mut filter: impl FnMut(u64) -> bool,
        recorded: bool,
    ) -> Option<HitResult> {
        let unit = ray.dir.length_squared();
        if !vec_is_valid(ray.origin)
            || !ray.dir.is_finite()
            || (unit - 1.0).abs() > UNIT_TOLERANCE
            || !unit.is_finite()
            || !ray.max_distance.is_finite()
            || ray.max_distance < 0.0
        {
            return None;
        }
        let translation = ray.dir.scale(ray.max_distance);
        let mut best: Option<HitResult> = None;
        let mut i = 0;
        while i < self.a.entries.len() {
            let id = self.a.entries[i].id;
            if !filter(id) {
                i += 1;
                continue;
            }
            let bits = nearest_word(self.a, self.b, self.frac, i, id);
            let e = &self.a.entries[i];
            let pose = self.posed(e);
            let mut saw_hull = false;
            for hull in hulls.iter().filter(|h| h.id == e.id) {
                saw_hull = true;
                let Some((t, normal)) = hull_contact(pose, hull, ray.origin, translation, 0.0) else {
                    continue;
                };
                let distance = t * ray.max_distance;
                if distance > ray.max_distance
                    || !distance.is_finite()
                    || best.is_some_and(|b| distance >= b.distance)
                {
                    continue;
                }
                best = Some(HitResult {
                    id: hull.id,
                    part: hull.part,
                    tag: hull.tag,
                    distance,
                    point: ray.origin + ray.dir.scale(distance),
                    normal,
                    bits,
                });
            }
            if saw_hull || !recorded {
                i += 1;
                continue;
            }
            for (part_index, part) in self.a.parts_of(e).iter().enumerate() {
                let world = compose(pose, part.offset);
                let Some((t, normal)) = ray_part(world, part.volume, ray) else {
                    continue;
                };
                if t > ray.max_distance || best.is_some_and(|b| t >= b.distance) {
                    continue;
                }
                best = Some(HitResult {
                    id: e.id,
                    part: part_index as u32,
                    tag: part.tag,
                    distance: t,
                    point: ray.origin + ray.dir.scale(t),
                    normal,
                    bits,
                });
            }
            i += 1;
        }
        best
    }
}

/// Whether `ray` has a finite origin, a unit direction and a finite non-negative length.
fn ray_is_valid(ray: HitRay) -> bool {
    let unit = ray.dir.length_squared();
    vec_is_valid(ray.origin)
        && ray.dir.is_finite()
        && (unit - 1.0).abs() <= UNIT_TOLERANCE
        && unit.is_finite()
        && ray.max_distance.is_finite()
        && ray.max_distance >= 0.0
}

/// Recorded word at `index` of frame A, or the later frame's word for `id` when `frac` is past
/// one half and that id was recorded there. A missing later entry keeps the earlier word.
fn nearest_word(a: &Frame, b: Option<&Frame>, frac: f32, index: usize, id: u64) -> u32 {
    let earlier = a.bits.get(index).copied().unwrap_or(0);
    match b.and_then(|frame| frame.word(id)) {
        Some(later) if frac > 0.5 => later,
        _ => earlier,
    }
}
fn transform_is_valid(t: Transform) -> bool {
    vec_is_valid(t.p)
        && vec_is_valid(t.q.v)
        && scalar_is_valid(t.q.s)
        && (t.q.v.dot(t.q.v) + t.q.s * t.q.s - 1.0).abs() <= UNIT_TOLERANCE
}

/// `a ∘ b`: `b` placed in `a`'s frame.
fn compose(a: Transform, b: Transform) -> Transform {
    Transform {
        p: a.apply(b.p),
        q: a.q.mul_quat(b.q),
    }
}

/// Positions lerped; rotations by normalized lerp on the short arc.
fn blend(a: Transform, b: Transform, t: f32) -> Transform {
    let p = Vec3::lerp(a.p, b.p, t);
    let bq = if a.q.v.dot(b.q.v) + a.q.s * b.q.s < 0.0 {
        Quaternion::new(-b.q.v, -b.q.s)
    } else {
        b.q
    };
    let k = 1.0 - t;
    let q = Quaternion::new(Vec3::blend2(k, a.q.v, t, bq.v), k * a.q.s + t * bq.s).normalize();
    Transform { p, q }
}

/// Entry fraction and world normal of one hull, or `None` on a definite miss.
fn hull_contact(
    entity_pose: Transform,
    hull: &HistoryHull<'_>,
    origin: Vec3,
    translation: Vec3,
    radius: f32,
) -> Option<(f32, Vec3)> {
    let pose = compose(entity_pose, hull.offset);
    let centre = pose.apply(hull.bound_centre);
    if swept_sphere_misses_bound(origin, translation, radius, centre, hull.bound_radius) {
        return None;
    }
    let hit = swept_sphere_planes_posed(pose, origin, translation, radius, hull.planes)?;
    Some((hit.t, hit.normal))
}

/// The ray's entry distance and outward normal against `volume` posed at `at`.
fn ray_part(at: Transform, volume: HitVolume, ray: HitRay) -> Option<(f32, Vec3)> {
    let o = at.inv_apply(ray.origin);
    let d = at.q.inv_rotate(ray.dir);
    let (t, n) = match volume {
        HitVolume::Sphere { radius } => ray_sphere(o, d, Vec3::ZERO, radius)?,
        HitVolume::Capsule { radius, half_height } => ray_capsule(o, d, radius, half_height)?,
        HitVolume::Box { half_extents } => ray_box(o, d, half_extents)?,
    };
    Some((t, at.q.rotate(n)))
}

/// Ray against a sphere (Ericson § 5.3.2), unit `d`. Starting inside is distance 0.
fn ray_sphere(o: Vec3, d: Vec3, c: Vec3, r: f32) -> Option<(f32, Vec3)> {
    let m = o - c;
    let b = m.dot(d);
    let cc = m.dot(m) - r * r;
    if cc <= 0.0 {
        return Some((0.0, -d));
    }
    if b > 0.0 {
        return None;
    }
    let disc = b * b - cc;
    if disc < 0.0 {
        return None;
    }
    let t = det_max(-b - sqrt(disc), 0.0);
    let p = m + d.scale(t);
    // A radius below the distance's precision can round the entry point to the center.
    Some((t, finite_radial_normal(p.scale(1.0 / r), p, -d)))
}

/// Keep the ordinary normal's operation order when its squared length remains within unit tolerance.
fn finite_radial_normal(normal: Vec3, radial: Vec3, fallback: Vec3) -> Vec3 {
    let length_squared = normal.length_squared();
    if length_squared.is_finite() && (length_squared - 1.0).abs() <= UNIT_TOLERANCE {
        normal
    } else {
        unit_or(radial, fallback)
    }
}

/// Normalize after component scaling so tiny radii cannot overflow an inverse length.
fn unit_or(v: Vec3, fallback: Vec3) -> Vec3 {
    let scale = det_max(v.x.abs(), det_max(v.y.abs(), v.z.abs()));
    if scale > 0.0 {
        Vec3::new(v.x / scale, v.y / scale, v.z / scale).normalize()
    } else {
        fallback
    }
}

/// Ray against a capsule along local Y: the side as an infinite cylinder clipped to the segment, the
/// caps as spheres (Ericson § 5.3.7).
fn ray_capsule(o: Vec3, d: Vec3, r: f32, h: f32) -> Option<(f32, Vec3)> {
    let cy = crate::float::det_clamp(o.y, -h, h);
    let to_axis = Vec3::new(o.x, o.y - cy, o.z);
    if to_axis.length_squared() <= r * r {
        return Some((0.0, -d));
    }
    let mut best: Option<(f32, Vec3)> = None;
    let a = d.x * d.x + d.z * d.z;
    if a > PARALLEL_EPS {
        let b = o.x * d.x + o.z * d.z;
        let c = o.x * o.x + o.z * o.z - r * r;
        let disc = b * b - a * c;
        if disc >= 0.0 {
            let t = (-b - sqrt(disc)) / a;
            let y = o.y + t * d.y;
            if t >= 0.0 && y >= -h && y <= h {
                let px = o.x + t * d.x;
                let pz = o.z + t * d.z;
                best = Some((
                    t,
                    finite_radial_normal(Vec3::new(px / r, 0.0, pz / r), Vec3::new(px, 0.0, pz), -d),
                ));
            }
        }
    }
    for cap in [Vec3::new(0.0, -h, 0.0), Vec3::new(0.0, h, 0.0)] {
        if let Some((t, n)) = ray_sphere(o, d, cap, r)
            && best.is_none_or(|(bt, _)| t < bt)
        {
            best = Some((t, n));
        }
    }
    best
}

/// Ray against a box centred at the origin by slabs (Ericson § 5.3.3).
fn ray_box(o: Vec3, d: Vec3, e: Vec3) -> Option<(f32, Vec3)> {
    let mut t_min = f32::NEG_INFINITY;
    let mut t_max = f32::INFINITY;
    let mut axis = 0usize;
    let mut sign = 0.0f32;
    for i in 0..3 {
        let (oi, di, ei) = (o.get(i), d.get(i), e.get(i));
        if di.abs() < PARALLEL_EPS {
            if oi < -ei || oi > ei {
                return None;
            }
            continue;
        }
        let inv = 1.0 / di;
        let (mut t1, mut t2) = ((-ei - oi) * inv, (ei - oi) * inv);
        let mut s = -1.0f32;
        if t1 > t2 {
            std::mem::swap(&mut t1, &mut t2);
            s = 1.0;
        }
        if t1 > t_min {
            t_min = t1;
            axis = i;
            sign = s;
        }
        t_max = det_min(t_max, t2);
        if t_min > t_max {
            return None;
        }
    }
    if t_max < 0.0 {
        return None;
    }
    if t_min <= 0.0 {
        return Some((0.0, -d));
    }
    let mut n = [0.0f32; 3];
    n[axis] = sign;
    Some((t_min, Vec3::new(n[0], n[1], n[2])))
}

fn save_transform(w: &mut DetWriter, t: Transform) {
    t.p.save(w);
    t.q.save(w);
}

fn load_transform(r: &mut DetReader<'_>) -> Result<Transform, DetStateError> {
    Ok(Transform {
        p: Vec3::load(r)?,
        q: Quaternion::load(r)?,
    })
}

fn save_part(w: &mut DetWriter, part: &HitPart) {
    w.u8(part.volume.kind());
    match part.volume {
        HitVolume::Sphere { radius } => w.f32(radius),
        HitVolume::Capsule { radius, half_height } => {
            w.f32(radius);
            w.f32(half_height);
        }
        HitVolume::Box { half_extents } => half_extents.save(w),
    }
    save_transform(w, part.offset);
    w.u32(part.tag);
}

fn load_part(r: &mut DetReader<'_>) -> Result<HitPart, DetStateError> {
    let volume = match r.u8()? {
        0 => HitVolume::Sphere { radius: r.f32()? },
        1 => HitVolume::Capsule {
            radius: r.f32()?,
            half_height: r.f32()?,
        },
        2 => HitVolume::Box {
            half_extents: Vec3::load(r)?,
        },
        k => return Err(DetStateError::bad_value(format_args!("hit volume kind {k}"))),
    };
    let part = HitPart {
        volume,
        offset: load_transform(r)?,
        tag: r.u32()?,
    };
    if !part.is_valid() {
        return Err(DetStateError::bad_value(
            "hit part with an invalid size or offset",
        ));
    }
    Ok(part)
}

/// The ordered hit-history layout for the frozen-format hash registry, including its
/// [`crate::state::snapshot`] frame. Floats retain their raw IEEE bits.
pub fn history_schema_fingerprint() -> String {
    format!(
        "le;frame=[magic:RGDS,version:u16:{},kind:u16:0,tag:phyhits\\0,state_version:u32:{},tick:u64,body_bytes:u32,hash:Mix:u64];body=[capacity_ticks:u32,max_entities:u32,max_parts_per_entity:u32,frames:u32,frame[frames]];frame=[tick:u64,entities:u32,entry[entities]];entry=[id:u64,pose:transform,parts:u32,part[parts]];transform=[p:f32x3,q_vector:f32x3,q_scalar:f32];part=[kind:u8,volume,offset:transform,tag:u32];volume=[0:sphere(radius:f32),1:capsule(radius:f32,half_height:f32),2:box(half_extents:f32x3)]",
        crate::state::FRAME_VERSION,
        HitHistory::STATE_VERSION
    )
}

impl DetState for HitHistory {
    const STATE_TAG: [u8; 8] = *b"phyhits\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let s = self.settings;
        w.u32(s.capacity_ticks);
        w.u32(s.max_entities);
        w.u32(s.max_parts_per_entity);
        w.length(self.frames.len());
        for f in &self.frames {
            w.u64(f.tick);
            w.length(f.entries.len());
            for e in &f.entries {
                w.u64(e.id);
                save_transform(w, e.pose);
                w.length(e.part_count as usize);
                for part in f.parts_of(e) {
                    save_part(w, part);
                }
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let settings = HitHistorySettings {
            capacity_ticks: r.u32()?,
            max_entities: r.u32()?,
            max_parts_per_entity: r.u32()?,
        };
        let mut h = Self::new(settings).map_err(DetStateError::bad_value)?;
        let frames = r.length()?;
        if frames > settings.capacity_ticks as usize {
            return Err(DetStateError::bad_value(
                "more hit history frames than capacity_ticks",
            ));
        }
        let mut last_tick: Option<u64> = None;
        for _ in 0..frames {
            let tick = r.u64()?;
            if last_tick.is_some_and(|t| tick <= t) {
                return Err(DetStateError::bad_value("hit history ticks must ascend"));
            }
            last_tick = Some(tick);
            let n = r.length()?;
            if n > settings.max_entities as usize {
                return Err(DetStateError::bad_value("hit history frame over max_entities"));
            }
            let mut frame = Frame {
                tick,
                entries: Vec::new(),
                parts: Vec::new(),
                bits: Vec::new(),
            };
            for _ in 0..n {
                let id = r.u64()?;
                if frame.entries.last().is_some_and(|e: &Entry| id <= e.id) {
                    return Err(DetStateError::bad_value("hit history ids must ascend"));
                }
                let pose = load_transform(r)?;
                if !transform_is_valid(pose) {
                    return Err(DetStateError::bad_value(
                        "hit history pose is outside its safe range or rotation is not unit length",
                    ));
                }
                let parts = r.length()?;
                if parts > settings.max_parts_per_entity as usize {
                    return Err(DetStateError::bad_value(
                        "hit history entity over max_parts_per_entity",
                    ));
                }
                let first_part = frame.parts.len() as u32;
                for _ in 0..parts {
                    frame.parts.push(load_part(r)?);
                }
                frame.entries.push(Entry {
                    id,
                    pose,
                    first_part,
                    part_count: parts as u32,
                });
            }
            // Hit bits are not in the saved body. A loaded frame reads them as 0.
            frame.bits.resize(frame.entries.len(), 0);
            frame.bits.shrink_to_fit();
            h.frames.push_back(frame);
        }
        Ok(h)
    }
}

impl StateHash for HitHistory {
    fn hash_into(&self, mix: &mut Mix) {
        let s = self.settings;
        mix.u64(u64::from(s.capacity_ticks));
        mix.u64(u64::from(s.max_entities));
        mix.u64(u64::from(s.max_parts_per_entity));
        mix.u64(self.frames.len() as u64);
        for f in &self.frames {
            mix.u64(f.tick);
            mix.u64(f.entries.len() as u64);
            for e in &f.entries {
                mix.u64(e.id);
                e.pose.hash_into(mix);
                mix.u64(u64::from(e.part_count));
                for part in f.parts_of(e) {
                    mix.u64(u64::from(part.volume.kind()));
                    match part.volume {
                        HitVolume::Sphere { radius } => mix.f32(radius),
                        HitVolume::Capsule { radius, half_height } => {
                            mix.f32(radius);
                            mix.f32(half_height);
                        }
                        HitVolume::Box { half_extents } => half_extents.hash_into(mix),
                    }
                    part.offset.hash_into(mix);
                    mix.u64(u64::from(part.tag));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
