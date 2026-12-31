// SPDX-License-Identifier: MPL-2.0
//! Solver-world snapshots, state hashing, validating recording and command-log capture (ADR-14304).
//!
//! [`World`] implements [`DetState`] (tag `phyworld`, version [`WORLD_SNAPSHOT_VERSION`]) and
//! [`StateHash`]. Every piece of simulation state a later step can observe is saved in a tagged,
//! little-endian, raw-IEEE-bits layout and folded into `StateHash`:
//!
//! - `WDEF`: physics settings from [`WorldDef`] (excluding [`Mode`], which is a local execution
//!   profile so [`Mode::Strict`] and [`Mode::Fast`] share snapshot bytes and state hashes).
//! - `STEP`: step counter and pending `split_island_id`.
//! - `BODY`: bodies in index order (poses, velocities, mass/inertia, forces, sleep timers,
//!   solver-set/island/contact-list links, shapes, tight AABBs and broadphase fat AABBs).
//! - `CONT`: contacts in index order (links, compound child indices, solver set, graph color,
//!   island link, every active `ContactSim` manifold with warm-start impulses, anchors and feature
//!   ids, SAT and simplex caches, the per-triangle mesh contact cache, recycle flags and cached
//!   poses) and the contact free-list `IdPool`.
//! - `PAIR`: live pair keys `(body_a, child_a, body_b, child_b)`, four `i32` each, in strictly
//!   ascending order. A pair whose children are both `NULL` hashes as the version-2 `u64` key, so
//!   convex-only worlds keep their version-2 state hashes.
//! - `ISLD`: islands in index order (body lists, contact links, removal counters) and the island
//!   free-list `IdPool`.
//! - `SSET`: solver sets in index order (body, contact and island lists) and the set free-list
//!   `IdPool`.
//! - `GRPH`: constraint graph (`force_overflow` and each color's canonical body bitset and ordered
//!   contact list, including the overflow color).
//! - `DISP` (optional): queued height-field displacement edits and the dirty-cell list of
//!   the last displacement stage. Written only when either list is non-empty, so worlds without
//!   displacement keep their snapshot bytes and state hashes.
//! - `CCDS` and `JNTS` (optional): continuous-collision and joint state, each written only when
//!   non-default.
//! - `EVTS` (optional): the contact hit-event threshold, the body slot free list, per-body event
//!   switches, user data and slot generations, and the end events queued for the next step.
//!   Written only when any of these differs from a fresh world's, so event-free worlds keep their
//!   snapshot bytes and state hashes.
//! - `SNSR` (optional): the sensor list with each sensor's current overlaps. Written only
//!   when it differs from the list rebuilt on load (every live sensor body in index order with no
//!   overlaps), so worlds whose sensors are idle keep their bytes and hashes.
//! - `WCMP` (optional): the contact recycling distance and each body's motion locks and user
//!   data (ADR-14728). Written only when any of them differs from its default, so worlds that never
//!   set them keep their bytes and state hashes.
//! - `DOMN` (optional): per-body dominance group for each live body whose group is not zero.
//!   Written only then, so a world that never sets a group keeps its bytes and state hash (ADR-15069).
//! - `PLNR` (optional): planar (2D XY) world configuration (`slab` thickness). Written and
//!   hashed only when [`WorldDef::planar`] is `Some`, so non-planar worlds keep their bytes and
//!   state hashes (ADR-15433).
//! - `ARTC` (optional, last): the articulations whose links are bodies of the world: per tree the
//!   links with their joints, bodies and graph joints, the generalized position, velocity and
//!   joint forces, and the warm-start impulses of the joint rows. Link masses are not stored; they
//!   are read from the link bodies. Written only when the world ever held an articulation, so
//!   other worlds keep their bytes and state hashes (ADR-16988).
//!
//! Derived state (`broad`, `last_stats`, `fast_bodies` and per-step scratch buffers) is never
//! saved or hashed; restore resets or recomputes it in a fixed order from the saved arrays.
//!
//! [`WorldRecorder`] provides a field-level validating mode inspired by Jolt's `StateRecorder`:
//! recording a run and re-stepping in validating mode pinpoints the exact tick, section tag and
//! byte offset of any divergence. [`WorldCommandLog`], [`WorldCapture`] and [`RecordedWorld`]
//! record every mutating [`World`] call with its tick so a snapshot plus command log replays to
//! identical hashes.

//! World snapshots, command logs and captures are rollback and diagnostic data, not frozen project
//! content (ADR-14405). The loader and [`upgrade_world_snapshot`] reject versions below
//! [`MIN_WORLD_SNAPSHOT_VERSION`] because older snapshots lack the per-feature support impulses
//! needed to continue a simulation exactly. Versioned state hashes must be compared within the same
//! `(STATE_TAG, STATE_VERSION)` namespace.

use std::collections::BTreeSet;
use std::fmt;

use crate::body::{
    Body, BodyDef, BodyShape, BodyType, DEFAULT_SAFETY_FACTOR, Filter, Material, MotionLocks, NULL, ShapeRole,
};
use crate::ccd::{ContinuousHitEvent, ContinuousSensorHit, ContinuousStats};
use crate::constants::{
    CONTACT_RECYCLE_DISTANCE, GRAPH_COLOR_COUNT, MAX_MANIFOLD_POINTS, MAX_MANIFOLDS, OVERFLOW_INDEX,
};
use crate::contact::sim::{
    CONTACT_RECYCLE, ContactCache, ContactSim, ENABLE_SPECULATIVE_POINTS, Manifold, ManifoldPoint,
    RELATIVE_TRANSFORM_VALID, SIM_DISJOINT, SIM_ENABLE_HIT_EVENT, SIM_RECYCLE_HINT, SIM_RECYCLED,
    SIM_STARTED_TOUCHING, SIM_STOPPED_TOUCHING, SIM_TOUCHING,
};
use crate::contact::{Contact, ContactEdge};
use crate::det_math::Mode;
use crate::event::{EventBuffers, ShapeId};
use crate::field::{DirtyCell, HeightDeltaEdit};
use crate::geom::planar::PlanarDef;
use crate::geom::shape::Shape;
use crate::graph::{BitSet, ConstraintGraph};
use crate::hash::{Mix, StateHash};
use crate::island::{
    AWAKE_SET, DISABLED_SET, FIRST_SLEEPING_SET, IdPool, Island, JointLink, STATIC_SET, SolverSet,
};
use crate::joint::{JointKind, JointSet};
use crate::linalg::{Aabb, Mat3, Quaternion, Transform, Vec3};
use crate::narrow::distance::SimplexCache;
use crate::narrow::manifold::SatCache;
use crate::narrow::mesh_contact::MeshContactCache;
use crate::sensor::Sensor;
use crate::solver::SolveStats;
use crate::solver::schedule::{ScheduleScratch, ScheduleState};
use crate::state::{self, DetReadLimits, DetReader, DetState, DetStateError, DetWriter};
use crate::world::{BodyId, PairKey, World, WorldDef, pair_key};

mod links;

/// Version word written at the start of every [`World`] snapshot body (ADR-14304). Version 3 adds
/// compound child indices to contacts and pair keys, multi-manifold contacts and mesh contact
/// caches (ADR-14549). Version 4 adds the source pose to mesh contact caches and the height-grid
/// collision layout of version-2 height grids (ADR-14729). Version 5 adds the per-feature
/// support impulse used by the resting contact row (ADR-15554).
pub const WORLD_SNAPSHOT_VERSION: u32 = 5;

/// The oldest [`World`] snapshot body version the loader accepts. Earlier frames omit the
/// contact load reference needed for exact continuation.
pub const MIN_WORLD_SNAPSHOT_VERSION: u32 = 5;

/// Section tag for world physics settings.
pub const TAG_WORLD_DEF: [u8; 4] = *b"WDEF";
/// Section tag for the step counter and pending island split.
pub const TAG_STEP: [u8; 4] = *b"STEP";
/// Section tag for the body array (including shapes and broadphase fat AABBs).
pub const TAG_BODIES: [u8; 4] = *b"BODY";
/// Section tag for the contact array and its free-list pool.
pub const TAG_CONTACTS: [u8; 4] = *b"CONT";
/// Section tag for the sorted live pair keys.
pub const TAG_PAIRS: [u8; 4] = *b"PAIR";
/// Section tag for the island array and its free-list pool.
pub const TAG_ISLANDS: [u8; 4] = *b"ISLD";
/// Section tag for the solver-set array and its free-list pool.
pub const TAG_SOLVER_SETS: [u8; 4] = *b"SSET";
/// Section tag for the constraint graph (per-color lists and overflow list).
pub const TAG_GRAPH: [u8; 4] = *b"GRPH";
/// Section tag for pending displacement edits and the last dirty-cell list. Optional: it follows
/// [`SECTION_TAGS`] only when either list is non-empty.
pub const TAG_DISPLACEMENT: [u8; 4] = *b"DISP";
/// Section tag for per-body continuous-collision, filter and sensor fields and the last step's
/// continuous sensor hits and hit events. Optional: written after [`TAG_DISPLACEMENT`] only when
/// [`World`] holds non-default CCD state, so worlds without it keep their pre-CCD bytes.
pub const TAG_CCD: [u8; 4] = *b"CCDS";
/// Section tag for joints: per-body collision groups, the joint set, joint island links and each
/// island's and solver set's joint list. Optional: written after [`TAG_CCD`] only when [`World`]
/// holds a joint slot or a nonzero collision group, so joint-free worlds keep their pre-joint bytes.
pub const TAG_JOINTS: [u8; 4] = *b"JNTS";
/// Section tag for solver scheduling requests: per-joint priority and substep multiplier,
/// per-body substep multiplier, per-pair contact priority and the retained banded-stage flag.
/// Optional: written after [`TAG_JOINTS`] only when any request differs from the default, so
/// unscheduled worlds keep their pre-schedule bytes (ADR-14733).
pub const TAG_SCHEDULE: [u8; 4] = *b"SCHD";
/// Section tag for event state: the hit-event threshold, the body slot free list, per-body event
/// metadata and pending end events. Optional: written after [`TAG_SCHEDULE`] (or [`TAG_JOINTS`]
/// when that is absent) only when [`World`] holds non-default event state (ADR-14731).
pub const TAG_EVENTS: [u8; 4] = *b"EVTS";
/// Section tag for the sensor list and each sensor's current overlaps. Optional: written after
/// [`TAG_EVENTS`] only when the list differs from the one rebuilt on load (ADR-14731).
pub const TAG_SENSORS: [u8; 4] = *b"SNSR";
/// Section tag for the contact recycling distance and per-body motion locks and user data.
/// Optional: written after [`TAG_SENSORS`] only when any of them differs from its default, so
/// worlds that never set them keep their bytes and state hashes (ADR-14728).
pub const TAG_WORLD_COMPLETE: [u8; 4] = *b"WCMP";
/// Section tag for per-body shape roles and complex query geometry: one query-only flag and one
/// optional query shape per body, in body-index order. Optional: written last, after
/// [`TAG_WORLD_COMPLETE`], only when a body is query-only or carries query geometry, so worlds without either keep their bytes.
pub const TAG_QUERY_GEOMETRY: [u8; 4] = *b"QGEO";
/// Section tag for sleep and mass-source state: per-body mass source, scale and base geometry,
/// start-asleep bodies not yet joined to their neighbors, and sleep and wake events staged for the
/// next step. Optional: written after [`TAG_QUERY_GEOMETRY`] only when [`World`] holds such state, so
/// worlds that use none of it keep their bytes (ADR-14785).
pub const TAG_SLEEP_MASS: [u8; 4] = *b"SLMS";
/// Section tag for per-body dominance groups. Optional: written after [`TAG_SLEEP_MASS`] only when
/// a live body has a non-zero group, so default worlds keep their bytes and state hashes (ADR-15069).
pub const TAG_DOMINANCE: [u8; 4] = *b"DOMN";
/// Section tag for planar (2D XY) world settings ([`WorldDef::planar`]). Optional: written after
/// [`TAG_DOMINANCE`] only when planar mode is enabled, so non-planar worlds keep their bytes and
/// state hashes (ADR-15433).
pub const TAG_PLANAR: [u8; 4] = *b"PLNR";
/// Section tag for articulations in the world. Optional: written after [`TAG_PLANAR`] only when
/// the world ever held an articulation, so other worlds keep their bytes and state hashes
/// (ADR-16988).
pub const TAG_ARTICULATIONS: [u8; 4] = *b"ARTC";
/// Optional section tags, in canonical wire order after [`SECTION_TAGS`]. Each appears at most once.
pub const OPTIONAL_SECTION_TAGS: [[u8; 4]; 12] = [
    TAG_DISPLACEMENT,
    TAG_CCD,
    TAG_JOINTS,
    TAG_SCHEDULE,
    TAG_EVENTS,
    TAG_SENSORS,
    TAG_WORLD_COMPLETE,
    TAG_QUERY_GEOMETRY,
    TAG_SLEEP_MASS,
    TAG_DOMINANCE,
    TAG_PLANAR,
    TAG_ARTICULATIONS,
];

/// The required section tags of [`WORLD_SNAPSHOT_VERSION`], in canonical wire order. The optional
/// [`OPTIONAL_SECTION_TAGS`] may follow them.
pub const SECTION_TAGS: [[u8; 4]; 8] = [
    TAG_WORLD_DEF,
    TAG_STEP,
    TAG_BODIES,
    TAG_CONTACTS,
    TAG_PAIRS,
    TAG_ISLANDS,
    TAG_SOLVER_SETS,
    TAG_GRAPH,
];

/// Upper bound on finite physical scalars accepted during snapshot restore, keeping squared norms
/// well below `f32::MAX` (`(1e9)^2 = 1e18 << 3.4e38`) so a hostile snapshot cannot trigger
/// overflow-to-NaN inside narrowphase or solver arithmetic.
pub(crate) const MAX_SAFE_SCALAR: f32 = 1.0e9;
/// Upper bound on local hull vertex coordinates and plane offsets.
const MAX_HULL_COORD: f32 = 1.0e6;
/// Upper bound on a restored hull's volume: the cube of the largest extent its coordinates allow.
/// Derived mass properties grow with size cubed (volume) and to the fifth power (inertia), so a
/// legitimate 400 m ground box already has a unit-density inertia near 1e10, past
/// [`MAX_SAFE_SCALAR`].
const MAX_HULL_VOLUME: f32 = (2.0 * MAX_HULL_COORD) * (2.0 * MAX_HULL_COORD) * (2.0 * MAX_HULL_COORD);
/// Upper bound on each entry of a restored hull's unit-density central inertia: volume times the
/// squared largest extent.
const MAX_HULL_INERTIA: f32 = MAX_HULL_VOLUME * (2.0 * MAX_HULL_COORD) * (2.0 * MAX_HULL_COORD);
/// Upper bound on `WorldDef::substeps` accepted by snapshot restore, preventing unbounded step loops
/// from untrusted bytes.
const MAX_SUBSTEPS: usize = 64;
/// Upper bound on `WorldDef::restitution_iterations` accepted by snapshot restore.
const MAX_RESTITUTION_ITERATIONS: usize = 64;
/// Upper bound on live/dead slot count for contacts (keys shift left by 1 bit into an `i32`).
const MAX_CONTACT_SLOTS: usize = (i32::MAX / 2) as usize;
/// All defined flag bits on [`ContactSim::flags`].
const ALLOWED_SIM_FLAGS: u32 = SIM_TOUCHING
    | SIM_DISJOINT
    | SIM_STARTED_TOUCHING
    | SIM_STOPPED_TOUCHING
    | SIM_ENABLE_HIT_EVENT
    | RELATIVE_TRANSFORM_VALID
    | ENABLE_SPECULATIVE_POINTS
    | SIM_RECYCLED
    | SIM_RECYCLE_HINT
    | CONTACT_RECYCLE;

/// Byte location of one tagged section inside an unframed [`World`] snapshot body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotSection {
    /// Four-byte ASCII tag (`WDEF`, `STEP`, `BODY`, `CONT`, `PAIR`, `ISLD`, `SSET`, `GRPH`, and
    /// the optional `DISP`, `CCDS`, `JNTS`, `SCHD`, `EVTS`, `SNSR` and `WCMP`).
    pub tag: [u8; 4],
    /// Byte offset of the 8-byte section header (`tag` + `payload_len`).
    pub header_offset: usize,
    /// Byte offset of the section payload.
    pub payload_offset: usize,
    /// Payload length in bytes.
    pub payload_len: usize,
}

impl SnapshotSection {
    /// End byte offset (`payload_offset + payload_len`) inside the unframed body.
    pub const fn payload_end(&self) -> usize {
        self.payload_offset + self.payload_len
    }
}

/// Inspect an unframed [`World`] snapshot body (as written by [`state::to_bytes`]) and return its
/// format version and tagged section table without decoding the payloads.
pub fn parse_sections(body: &[u8]) -> Result<(u32, Vec<SnapshotSection>), DetStateError> {
    let mut r = DetReader::new(body, DetReadLimits::DEFAULT)?;
    let version = r.u32()?;
    check_version(version)?;
    let count = r.u32()? as usize;
    check_section_count(count)?;
    let optional = optional_tags(&r, count)?;
    check_optional_for_version(version, &optional)?;
    let mut sections = Vec::with_capacity(count);
    for &expected_tag in SECTION_TAGS.iter().chain(optional.iter()) {
        let header_offset = r.position();
        let tag = r.array::<4>()?;
        if tag != expected_tag {
            return Err(DetStateError::bad_value(format_args!(
                "section tag {:?}, expected {:?}",
                tag, expected_tag
            )));
        }
        let payload_len = r.u32()? as usize;
        let payload_offset = r.position();
        let _ = r.raw(payload_len)?;
        sections.push(SnapshotSection {
            tag,
            header_offset,
            payload_offset,
            payload_len,
        });
    }
    r.finish()?;
    Ok((version, sections))
}

/// Accept [`MIN_WORLD_SNAPSHOT_VERSION`] through [`WORLD_SNAPSHOT_VERSION`].
fn check_version(version: u32) -> Result<(), DetStateError> {
    if !(MIN_WORLD_SNAPSHOT_VERSION..=WORLD_SNAPSHOT_VERSION).contains(&version) {
        return Err(DetStateError::BadVersion {
            found: version,
            expected: WORLD_SNAPSHOT_VERSION,
        });
    }
    Ok(())
}

/// A version-3 body cannot hold a section that version 4 introduced.
fn check_optional_for_version(version: u32, optional: &[[u8; 4]]) -> Result<(), DetStateError> {
    if version < 4 && optional.contains(&TAG_WORLD_COMPLETE) {
        return Err(DetStateError::bad_value(
            "world-complete section in a version-3 snapshot",
        ));
    }
    Ok(())
}

fn check_section_count(count: usize) -> Result<(), DetStateError> {
    let min = SECTION_TAGS.len();
    let max = min + OPTIONAL_SECTION_TAGS.len();
    if count < min || count > max {
        return Err(DetStateError::bad_value(format_args!(
            "world snapshot section count {count}, expected {min} to {max}"
        )));
    }
    Ok(())
}

/// The optional section tags present in a body with `count` sections, found by scanning the
/// headers after the required sections without moving `r`. They must appear in
/// [`OPTIONAL_SECTION_TAGS`] order with no repeats.
fn optional_tags(r: &DetReader<'_>, count: usize) -> Result<Vec<[u8; 4]>, DetStateError> {
    let mut scan = r.clone();
    for _ in 0..SECTION_TAGS.len() {
        let _ = scan.array::<4>()?;
        let len = scan.u32()? as usize;
        let _ = scan.raw(len)?;
    }
    let mut tags = Vec::with_capacity(count - SECTION_TAGS.len());
    let mut next = 0;
    for _ in SECTION_TAGS.len()..count {
        let tag = scan.array::<4>()?;
        let Some(offset) = OPTIONAL_SECTION_TAGS[next..].iter().position(|&t| t == tag) else {
            return Err(DetStateError::bad_value(format_args!(
                "optional section tag {tag:?} out of order or unknown"
            )));
        };
        next += offset + 1;
        tags.push(tag);
        let len = scan.u32()? as usize;
        let _ = scan.raw(len)?;
    }
    Ok(tags)
}

/// Write `tag`, a `u32` body length, then the body. The body is written in place and its length patched
/// afterwards, so a save into a reused buffer allocates nothing per section; the bytes match a body
/// written to its own buffer and copied in.
fn write_section(w: &mut DetWriter, tag: [u8; 4], body: impl FnOnce(&mut DetWriter)) {
    w.raw(&tag);
    let len_at = w.written();
    w.u32(0);
    let body_start = w.written();
    body(w);
    let len = w.written() - body_start;
    match u32::try_from(len) {
        Ok(n) => w.patch_u32(len_at, n),
        Err(_) => w.fail(DetStateError::LengthLimit {
            len: len as u64,
            limit: u64::from(u32::MAX),
        }),
    }
}

fn read_section<T>(
    r: &mut DetReader<'_>,
    expected_tag: [u8; 4],
    decode: impl FnOnce(&mut DetReader<'_>) -> Result<T, DetStateError>,
) -> Result<T, DetStateError> {
    let tag = r.array::<4>()?;
    if tag != expected_tag {
        return Err(DetStateError::bad_value(format_args!(
            "section tag {:?}, expected {:?}",
            tag, expected_tag
        )));
    }
    let payload_len = r.u32()? as usize;
    let payload = r.raw(payload_len)?;
    let mut sub = DetReader::new(payload, r.limits())?;
    let value = decode(&mut sub)?;
    sub.finish()?;
    Ok(value)
}

fn save_world_def(def: &WorldDef, w: &mut DetWriter) {
    let WorldDef {
        gravity,
        restitution_threshold,
        restitution_iterations,
        contact_speed,
        contact_hertz,
        contact_damping_ratio,
        max_linear_speed,
        enable_sleep,
        enable_warm_starting,
        enable_continuous,
        substeps,
        // Local execution profile: Strict and Fast share snapshot bytes and state hashes.
        mode: _,
        // Saved in the optional event section only when it differs from the default.
        hit_event_threshold: _,
        force_overflow,
        // Saved in the optional `PLNR` section only when `Some`.
        planar: _,
    } = *def;
    gravity.save(w);
    w.f32(restitution_threshold);
    w.length(restitution_iterations);
    w.f32(contact_speed);
    w.f32(contact_hertz);
    w.f32(contact_damping_ratio);
    w.f32(max_linear_speed);
    w.bool(enable_sleep);
    w.bool(enable_warm_starting);
    w.bool(enable_continuous);
    w.length(substeps);
    w.bool(force_overflow);
}

fn load_world_def(r: &mut DetReader<'_>) -> Result<WorldDef, DetStateError> {
    let gravity = Vec3::load(r)?;
    let restitution_threshold = r.f32()?;
    let restitution_iterations = r.u32()? as usize;
    let contact_speed = r.f32()?;
    let contact_hertz = r.f32()?;
    let contact_damping_ratio = r.f32()?;
    let max_linear_speed = r.f32()?;
    let enable_sleep = r.bool()?;
    let enable_warm_starting = r.bool()?;
    let enable_continuous = r.bool()?;
    let substeps = r.u32()? as usize;
    let force_overflow = r.bool()?;
    if !vec3_ok(gravity)
        || !scalar_ok(restitution_threshold)
        || restitution_threshold < 0.0
        || !scalar_ok(contact_speed)
        || contact_speed < 0.0
        || !scalar_ok(contact_hertz)
        || contact_hertz < 0.0
        || !scalar_ok(contact_damping_ratio)
        || contact_damping_ratio < 0.0
        || !scalar_ok(max_linear_speed)
        || max_linear_speed < 0.0
    {
        return Err(DetStateError::bad_value(
            "world settings contain non-finite or negative value",
        ));
    }
    if restitution_iterations > MAX_RESTITUTION_ITERATIONS {
        return Err(DetStateError::bad_value(format_args!(
            "restitution_iterations {restitution_iterations} > {MAX_RESTITUTION_ITERATIONS}"
        )));
    }
    if substeps > MAX_SUBSTEPS {
        return Err(DetStateError::bad_value(format_args!(
            "substeps {substeps} > {MAX_SUBSTEPS}"
        )));
    }
    Ok(WorldDef {
        gravity,
        restitution_threshold,
        restitution_iterations,
        contact_speed,
        contact_hertz,
        contact_damping_ratio,
        max_linear_speed,
        enable_sleep,
        enable_warm_starting,
        enable_continuous,
        substeps,
        mode: Mode::Strict,
        hit_event_threshold: DEFAULT_HIT_EVENT_THRESHOLD,
        force_overflow,
        planar: None,
    })
}

fn hash_world_def(def: &WorldDef, mix: &mut Mix) {
    let WorldDef {
        gravity,
        restitution_threshold,
        restitution_iterations,
        contact_speed,
        contact_hertz,
        contact_damping_ratio,
        max_linear_speed,
        enable_sleep,
        enable_warm_starting,
        enable_continuous,
        substeps,
        // Local execution profile: Strict and Fast hash identically.
        mode: _,
        // Folded with the optional event state only when it differs from the default.
        hit_event_threshold: _,
        force_overflow,
        // Folded with the optional planar state only when `Some`.
        planar: _,
    } = *def;
    gravity.hash_into(mix);
    mix.f32(restitution_threshold);
    mix.u64(restitution_iterations as u64);
    mix.f32(contact_speed);
    mix.f32(contact_hertz);
    mix.f32(contact_damping_ratio);
    mix.f32(max_linear_speed);
    mix.u64(u64::from(enable_sleep));
    mix.u64(u64::from(enable_warm_starting));
    mix.u64(u64::from(enable_continuous));
    mix.u64(substeps as u64);
    mix.u64(u64::from(force_overflow));
}

fn scalar_ok(x: f32) -> bool {
    x.is_finite() && x.abs() <= MAX_SAFE_SCALAR
}

fn vec3_ok(v: Vec3) -> bool {
    scalar_ok(v.x) && scalar_ok(v.y) && scalar_ok(v.z)
}

fn quat_is_unit(q: Quaternion) -> bool {
    vec3_ok(q.v) && scalar_ok(q.s) && (q.v.dot(q.v) + q.s * q.s - 1.0).abs() <= 0.1
}

fn mat3_ok(m: Mat3) -> bool {
    vec3_ok(m.cx) && vec3_ok(m.cy) && vec3_ok(m.cz)
}

/// Body inertia grows with size to the fifth power (a 100 m dynamic hull at 1000 kg/m^3 passes
/// 1e10), so it is only required to be finite rather than bounded by [`MAX_SAFE_SCALAR`].
fn mat3_finite(m: Mat3) -> bool {
    m.cx.is_finite() && m.cy.is_finite() && m.cz.is_finite()
}

fn aabb_is_valid(a: Aabb) -> bool {
    vec3_ok(a.lower)
        && vec3_ok(a.upper)
        && a.lower.x <= a.upper.x
        && a.lower.y <= a.upper.y
        && a.lower.z <= a.upper.z
}

fn shape_is_safe(shape: &Shape) -> bool {
    if !shape.is_valid() {
        return false;
    }
    match shape {
        Shape::Sphere(s) => vec3_ok(s.center) && scalar_ok(s.radius) && s.radius > 0.0,
        Shape::Capsule(c) => {
            vec3_ok(c.center1) && vec3_ok(c.center2) && scalar_ok(c.radius) && c.radius > 0.0
        }
        Shape::HalfSpace(p) => vec3_ok(p.normal) && scalar_ok(p.offset),
        Shape::Hull(h) => validate_hull_full(h),
        Shape::Mesh(m) => vec3_ok(m.scale) && validate_mesh_data(&m.data),
        Shape::HeightField(hf) => {
            use crate::geom::tri_source::TriangleSource;
            let f = hf.grid().frame();
            hf.is_valid()
                && aabb_is_valid(hf.bounds())
                && scalar_ok(f.origin[0])
                && scalar_ok(f.origin[1])
                && scalar_ok(f.spacing)
                && f.spacing > 0.0
                && scalar_ok(f.height_scale.value())
                && (!matches!(f.height_scale, crate::geom::height::Scale::Div(_))
                    || f.height_scale.value() != 0.0)
                && hf
                    .grid()
                    .raw_samples()
                    .iter()
                    .all(|&s| s.is_nan() || scalar_ok(f.height_scale.apply(s)))
        }
        Shape::Compound(c) => c.children().iter().all(|child| {
            !matches!(child.shape, Shape::Compound(_))
                && vec3_ok(child.transform.p)
                && quat_is_unit(child.transform.q)
                && shape_is_safe(&child.shape)
        }),
    }
}

/// Structural checks on restored mesh data, so a hostile snapshot cannot drive BVH traversal or
/// triangle lookup out of bounds: every index in range, per-triangle and per-vertex arrays sized to
/// their owners, BVH children strictly after their parent (traversal terminates) and leaves inside
/// the triangle array.
fn validate_mesh_data(d: &crate::geom::mesh::MeshData) -> bool {
    let tris = d.triangles.len();
    let verts = d.vertices.len();
    // Surface area sums over every triangle, so a large terrain mesh legitimately exceeds
    // `MAX_SAFE_SCALAR`; it only has to be a finite, non-negative number.
    if tris == 0
        || d.nodes.is_empty()
        || !aabb_is_valid(d.bounds)
        || !d.surface_area.is_finite()
        || d.surface_area < 0.0
    {
        return false;
    }
    if !d.vertices.iter().all(|&v| {
        vec3_ok(v)
            && v.x.abs() <= MAX_HULL_COORD
            && v.y.abs() <= MAX_HULL_COORD
            && v.z.abs() <= MAX_HULL_COORD
    }) {
        return false;
    }
    if !d
        .triangles
        .iter()
        .all(|t| (t.index1 as usize) < verts && (t.index2 as usize) < verts && (t.index3 as usize) < verts)
    {
        return false;
    }
    let sized = |len: usize, want: usize| len == 0 || len == want;
    if d.material_indices.len() != tris
        || d.flags.len() != tris
        || !sized(d.edge_angles.len(), 3 * tris)
        || !sized(d.vertex_flags.len(), verts)
        || !sized(d.vertex_ring_cliff_counts.len(), verts)
        || !sized(d.vertex_ring_starts.len(), verts + 1)
        || d.vertex_ring_starts.is_empty() != d.vertex_ring_cliff_counts.is_empty()
    {
        return false;
    }
    if let (Some(&first), Some(&last)) = (d.vertex_ring_starts.first(), d.vertex_ring_starts.last())
        && (first != 0
            || last as usize != d.vertex_ring_entries.len()
            || d.vertex_ring_starts.windows(2).any(|w| w[0] > w[1])
            || d.vertex_ring_cliff_counts.iter().enumerate().any(|(i, &c)| {
                usize::from(c) > (d.vertex_ring_starts[i + 1] - d.vertex_ring_starts[i]) as usize
            }))
    {
        return false;
    }
    // Ring counts and entries are read only through the starts array: without it, both are empty.
    if d.vertex_ring_starts.is_empty()
        && (!d.vertex_ring_cliff_counts.is_empty() || !d.vertex_ring_entries.is_empty())
    {
        return false;
    }
    let nodes = d.nodes.len();
    d.nodes.iter().enumerate().all(|(i, n)| {
        if !vec3_ok(n.lower) || !vec3_ok(n.upper) {
            return false;
        }
        if n.is_leaf() {
            let start = n.triangle_offset as usize;
            n.triangle_count() > 0
                && start
                    .checked_add(n.triangle_count())
                    .is_some_and(|end| end <= tris)
        } else {
            let right = i.checked_add(n.right_child_offset());
            n.right_child_offset() >= 2 && i + 1 < nodes && right.is_some_and(|r| r < nodes)
        }
    })
}

fn validate_hull_full(h: &crate::narrow::hull::Hull) -> bool {
    if !aabb_is_valid(h.aabb)
        || !scalar_ok(h.inner_radius)
        || h.inner_radius <= 0.0
        || !vec3_ok(h.center)
        || !h.volume.is_finite()
        || h.volume <= 0.0
        || h.volume > MAX_HULL_VOLUME
        || ![h.central_inertia.cx, h.central_inertia.cy, h.central_inertia.cz]
            .iter()
            .all(|c| {
                c.is_finite()
                    && c.x.abs() <= MAX_HULL_INERTIA
                    && c.y.abs() <= MAX_HULL_INERTIA
                    && c.z.abs() <= MAX_HULL_INERTIA
            })
    {
        return false;
    }
    if !h.points.iter().all(|p| {
        p.is_finite()
            && p.x.abs() <= MAX_HULL_COORD
            && p.y.abs() <= MAX_HULL_COORD
            && p.z.abs() <= MAX_HULL_COORD
    }) {
        return false;
    }
    if !h.edge_cosines.iter().all(|c| c.is_finite() && c.abs() <= 1.001) {
        return false;
    }
    if !h.planes.iter().all(|p| {
        p.normal.is_finite()
            && p.offset.is_finite()
            && p.offset.abs() <= MAX_HULL_COORD
            && (p.normal.dot(p.normal) - 1.0).abs() <= 1.0e-3
    }) {
        return false;
    }
    let ne = h.edges.len();
    for (ei, e) in h.edges.iter().enumerate() {
        if usize::from(e.twin) != (ei ^ 1) {
            return false;
        }
        let twin = h.edges[usize::from(e.twin)];
        if e.origin == twin.origin || e.face == twin.face {
            return false;
        }
        let next = h.edges[usize::from(e.next)];
        if next.face != e.face || next.origin != twin.origin {
            return false;
        }
    }
    // Every face loop must close within `ne` steps and have at least 3 edges.
    for (fi, f) in h.faces.iter().enumerate() {
        let first = usize::from(f.edge);
        let mut cur = first;
        let mut steps = 0usize;
        loop {
            if steps >= ne {
                return false;
            }
            let e = h.edges[cur];
            if usize::from(e.face) != fi {
                return false;
            }
            cur = usize::from(e.next);
            steps += 1;
            if cur == first {
                break;
            }
        }
        if steps < 3 {
            return false;
        }
    }
    // Every vertex fan must close within `ne` steps (prevents infinite loops in incident-face search).
    for (vi, v) in h.vertices.iter().enumerate() {
        let first = usize::from(v.edge);
        let mut cur = first;
        let mut steps = 0usize;
        loop {
            if steps >= ne {
                return false;
            }
            let e = h.edges[cur];
            if usize::from(e.origin) != vi {
                return false;
            }
            let twin = h.edges[usize::from(e.twin)];
            cur = usize::from(twin.next);
            steps += 1;
            if cur == first {
                break;
            }
        }
        if steps < 3 {
            return false;
        }
    }
    true
}

fn shape_vertex_count(shape: &Shape) -> usize {
    match shape {
        Shape::Sphere(_) => 1,
        Shape::Capsule(_) => 2,
        Shape::Hull(h) => h.points.len(),
        Shape::HalfSpace(_) => 0,
        // The convex side of a mesh or height-field pair meets one triangle at a time.
        Shape::Mesh(_) | Shape::HeightField(_) => 3,
        // A contact never runs on a compound directly: it names a child.
        Shape::Compound(_) => 0,
    }
}

/// The shape a contact side runs on: the compound child named by `child`, or the body's shape.
/// `None` when `child` does not name a child of a compound body, or names one on a non-compound.
fn contact_side_shape(body: &Body, child: i32) -> Option<&Shape> {
    match (body.shape.geometry.as_ref(), child) {
        (Shape::Compound(_), NULL) => None,
        (Shape::Compound(c), i) if i >= 0 => c.child(i as usize).map(|ch| &ch.shape),
        (Shape::Compound(_), _) => None,
        (shape, NULL) => Some(shape),
        _ => None,
    }
}

fn validate_pool(
    pool: &IdPool,
    len: usize,
    slot_alive: impl Fn(usize) -> bool,
    name: &'static str,
) -> Result<(), DetStateError> {
    if pool.next < 0 || pool.next as usize != len {
        return Err(DetStateError::bad_value(format_args!(
            "{name} pool next {} != len {len}",
            pool.next
        )));
    }
    let mut in_free = vec![false; len];
    for &id in &pool.free {
        if id < 0 || id as usize >= len {
            return Err(DetStateError::bad_value(format_args!(
                "{name} pool free id {id} out of range 0..{len}"
            )));
        }
        let idx = id as usize;
        if slot_alive(idx) {
            return Err(DetStateError::bad_value(format_args!(
                "{name} pool free id {id} is marked alive"
            )));
        }
        if in_free[idx] {
            return Err(DetStateError::bad_value(format_args!(
                "{name} pool has duplicate free id {id}"
            )));
        }
        in_free[idx] = true;
    }
    for (idx, &free) in in_free.iter().enumerate() {
        if !slot_alive(idx) && !free {
            return Err(DetStateError::bad_value(format_args!(
                "{name} dead slot {idx} missing from free list"
            )));
        }
    }
    Ok(())
}

fn validate_body(
    body: &Body,
    idx: usize,
    sets: &[SolverSet],
    islands: &[Island],
    contact_count: usize,
) -> Result<(), DetStateError> {
    let Body {
        alive,
        body_type,
        set_index,
        local_index,
        island_id,
        island_index,
        head_contact_key,
        contact_count: body_contacts,
        sleep_threshold,
        sleep_time,
        enable_sleep: _,
        allow_fast_rotation: _,
        continuous: _,
        // Checked when the optional CCDS and JNTS sections load (`Body::load_ccd_state`, the joint section).
        is_bullet: _,
        had_time_of_impact: _,
        safety_factor: _,
        collision_group: _,
        gyroscopic: _,
        is_fast: _,
        // Lock bits are checked when the WCMP section loads (`Body::load_complete_state`).
        motion_locks: _,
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
        // Checked when the optional SLMS section loads (`load_sleep_mass`).
        mass_override: _,
        scale: _,
        base_geometry: _,
        // Event metadata is checked when the optional EVTS section loads (`Body::load_event_state`);
        // any `user_data` value is valid.
        user_data: _,
        generation: _,
        // Per-step move-event scratch, reset at the start of every step.
        body_move_index: _,
        // Checked when the optional DOMN section loads (`load_dominance`).
        dominance: _,
        shape:
            BodyShape {
                geometry,
                local_bounds: _,
                shape_kind: _,
                is_finite_convex: _,
                density,
                material:
                    Material {
                        friction,
                        restitution,
                        rolling_resistance,
                        tangent_velocity,
                    },
                filter: _,
                is_sensor,
                enable_sensor_events: _,
                enable_pre_solve_events: _,
                enable_custom_filtering: _,
                query_only,
                query_geometry,
                aabb,
                fat_aabb,
                aabb_margin,
                // Rebuilt from the sensor list by `link_sensors`.
                sensor_index: _,
                enable_contact_events: _,
                enable_hit_events: _,
                user_data: _,
                generation: _,
            },
    } = body;

    if *query_only && *is_sensor {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} is both a sensor and query-only"
        )));
    }
    if let Some(complex) = query_geometry.as_deref()
        && (matches!(complex, Shape::HalfSpace(_)) || !shape_is_safe(complex))
    {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} carries invalid query geometry"
        )));
    }
    if !*alive {
        // A destroyed slot keeps its last simulation values (they feed the hash) but must be
        // unlinked from every set, island and contact list; reuse overwrites the whole body.
        if *set_index != NULL
            || *local_index != NULL
            || *island_id != NULL
            || *island_index != NULL
            || *head_contact_key != NULL
            || *body_contacts != 0
        {
            return Err(DetStateError::bad_value(format_args!(
                "dead body {idx} is still linked to a set, island or contact"
            )));
        }
        return Ok(());
    }
    if *body_type == BodyType::Dynamic
        && (matches!(
            geometry.as_ref(),
            Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_)
        ) || matches!(geometry.as_ref(), Shape::Compound(c) if c.has_static_only_child()))
    {
        return Err(DetStateError::bad_value(format_args!(
            "dynamic body {idx} carries a static-only shape"
        )));
    }
    if !shape_is_safe(geometry)
        || !scalar_ok(*density)
        || *density < 0.0
        || !scalar_ok(*friction)
        || *friction < 0.0
        || !scalar_ok(*restitution)
        || *restitution < 0.0
        || !scalar_ok(*rolling_resistance)
        || *rolling_resistance < 0.0
        || !vec3_ok(*tangent_velocity)
        || !aabb_is_valid(*aabb)
        || !aabb_is_valid(*fat_aabb)
        || !scalar_ok(*aabb_margin)
        || *aabb_margin < 0.0
        || !scalar_ok(*sleep_threshold)
        || *sleep_threshold < 0.0
        || !scalar_ok(*sleep_time)
        || *sleep_time < 0.0
        || !vec3_ok(transform.p)
        || !quat_is_unit(transform.q)
        || !vec3_ok(*center)
        || !vec3_ok(*center0)
        || !quat_is_unit(*rotation0)
        || !vec3_ok(*local_center)
        || !vec3_ok(*force)
        || !vec3_ok(*torque)
        || !scalar_ok(*mass)
        || *mass < 0.0
        || !scalar_ok(*inv_mass)
        || *inv_mass < 0.0
        || !mat3_finite(*inertia)
        || !mat3_ok(*inv_inertia_local)
        || !mat3_ok(*inv_inertia_world)
        || !scalar_ok(*min_extent)
        || *min_extent < 0.0
        || !vec3_ok(*max_extent)
        || !scalar_ok(*linear_damping)
        || *linear_damping < 0.0
        || !scalar_ok(*angular_damping)
        || *angular_damping < 0.0
        || !scalar_ok(*gravity_scale)
        || !vec3_ok(*linear_velocity)
        || !vec3_ok(*angular_velocity)
        || !vec3_ok(*delta_position)
        || !quat_is_unit(*delta_rotation)
    {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} has invalid or non-finite state"
        )));
    }

    if *set_index < 0 || *set_index as usize >= sets.len() || !sets[*set_index as usize].alive {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} set_index {set_index} out of range"
        )));
    }
    let set = &sets[*set_index as usize];
    if *local_index < 0 || *local_index as usize >= set.bodies.len() {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} local_index {local_index} out of range"
        )));
    }
    if *set_index == DISABLED_SET {
        // `World::disable_body` removes the body from its island and destroys its contacts, so a
        // disabled body of any type carries neither.
        if *island_id != NULL || *island_index != NULL || *head_contact_key != NULL || *body_contacts != 0 {
            return Err(DetStateError::bad_value(format_args!(
                "disabled body {idx} has an island or contacts"
            )));
        }
    } else if *body_type == BodyType::Static {
        if *set_index != STATIC_SET || *island_id != NULL || *island_index != NULL {
            return Err(DetStateError::bad_value(format_args!(
                "static body {idx} must be in static set with no island"
            )));
        }
    } else {
        if *set_index < AWAKE_SET {
            return Err(DetStateError::bad_value(format_args!(
                "non-static body {idx} in invalid set {set_index}"
            )));
        }
        if *island_id < 0 || *island_id as usize >= islands.len() || !islands[*island_id as usize].alive {
            return Err(DetStateError::bad_value(format_args!(
                "body {idx} island_id {island_id} out of range"
            )));
        }
        if *island_index < 0 || *island_index as usize >= islands[*island_id as usize].bodies.len() {
            return Err(DetStateError::bad_value(format_args!(
                "body {idx} island_index {island_index} out of range"
            )));
        }
    }
    if *body_contacts < 0 {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} negative contact_count {body_contacts}"
        )));
    }
    if *head_contact_key == NULL {
        if *body_contacts != 0 {
            return Err(DetStateError::bad_value(format_args!(
                "body {idx} has null contact head but count {body_contacts}"
            )));
        }
    } else if *head_contact_key < 0 || ((*head_contact_key >> 1) as usize) >= contact_count {
        return Err(DetStateError::bad_value(format_args!(
            "body {idx} head_contact_key {head_contact_key} out of range"
        )));
    }
    Ok(())
}

fn validate_contact_sim(
    sim: &ContactSim,
    cid: usize,
    shapes: Option<(&Shape, &Shape)>,
) -> Result<(), DetStateError> {
    let ContactSim {
        flags,
        manifold_count,
        // Every active manifold, inline or stored, is checked through `manifolds()` below.
        manifold: _,
        multi_manifolds: _,
        cached_rotation_a,
        cached_rotation_b,
        cached_relative_pose: Transform { p, q },
        friction,
        restitution,
        rolling_resistance,
        tangent_velocity,
        cache,
        mesh_cache,
    } = sim;

    if *flags & !ALLOWED_SIM_FLAGS != 0 {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} unknown sim flags {flags:#x}"
        )));
    }
    if *manifold_count > MAX_MANIFOLDS {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} invalid manifold count"
        )));
    }
    if !quat_is_unit(*cached_rotation_a)
        || !quat_is_unit(*cached_rotation_b)
        || !vec3_ok(*p)
        || !quat_is_unit(*q)
        || !scalar_ok(*friction)
        || *friction < 0.0
        || !scalar_ok(*restitution)
        || *restitution < 0.0
        || !scalar_ok(*rolling_resistance)
        || *rolling_resistance < 0.0
        || !vec3_ok(*tangent_velocity)
    {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} sim contains invalid or non-finite float"
        )));
    }
    for m in sim.manifolds() {
        validate_manifold(m, cid)?;
    }
    let mesh_side = shapes.is_some_and(|(a, b)| is_triangle_source(a) || is_triangle_source(b));
    // A mesh pair may legally have no mesh cache: the narrow phase creates it on the pair's first
    // update, and height-field displacement clears it on every live contact of the displaced field.
    if shapes.is_some() && mesh_cache.is_some() && !mesh_side {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} carries a mesh cache on a convex pair"
        )));
    }
    match shapes {
        Some((shape_a, shape_b)) if mesh_side => {
            validate_contact_cache(cache, cid, None)?;
            if let Some(mc) = mesh_cache {
                // Narrowphase runs the triangle as proxy A (three vertices) and the convex side as
                // proxy B; a compound side resolves to its child before this point.
                let convex = if is_triangle_source(shape_a) {
                    shape_b
                } else {
                    shape_a
                };
                validate_mesh_cache(mc, cid, Some(convex))?;
            }
        }
        Some(pair) => validate_contact_cache(cache, cid, Some(pair))?,
        None => {
            validate_contact_cache(cache, cid, None)?;
            if let Some(mc) = mesh_cache {
                validate_mesh_cache(mc, cid, None)?;
            }
        }
    }
    Ok(())
}

fn is_triangle_source(shape: &Shape) -> bool {
    matches!(shape, Shape::Mesh(_) | Shape::HeightField(_))
}

fn validate_manifold(m: &Manifold, cid: usize) -> Result<(), DetStateError> {
    let Manifold {
        points,
        normal,
        twist_impulse,
        friction_impulse,
        rolling_impulse,
        point_count,
    } = m;
    if *point_count > MAX_MANIFOLD_POINTS {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} invalid manifold point count"
        )));
    }
    if !vec3_ok(*normal)
        || !scalar_ok(*twist_impulse)
        || !vec3_ok(*friction_impulse)
        || !vec3_ok(*rolling_impulse)
    {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} sim contains invalid or non-finite float"
        )));
    }
    for pt in &points[..*point_count] {
        let ManifoldPoint {
            anchor_a,
            anchor_b,
            separation: pt_sep,
            normal_impulse,
            support_impulse,
            total_normal_impulse,
            normal_velocity,
            base_separation,
            feature_id: _,
            triangle_index: _,
            persisted: _,
            triangle_feature: _,
            mesh_flags: _,
        } = *pt;
        if !vec3_ok(anchor_a)
            || !vec3_ok(anchor_b)
            || !scalar_ok(pt_sep)
            || !scalar_ok(normal_impulse)
            || !scalar_ok(support_impulse)
            || support_impulse < 0.0
            || !scalar_ok(total_normal_impulse)
            || !scalar_ok(normal_velocity)
            || !scalar_ok(base_separation)
        {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} manifold point contains invalid float"
            )));
        }
    }
    Ok(())
}

/// Checks a GJK/SAT warm start. With the pair's shapes, simplex and SAT indices must address real
/// vertices, faces and edges.
fn validate_contact_cache(
    cache: &ContactCache,
    cid: usize,
    shapes: Option<(&Shape, &Shape)>,
) -> Result<(), DetStateError> {
    let ContactCache {
        simplex:
            SimplexCache {
                metric,
                count,
                index_a: simplex_a,
                index_b: simplex_b,
            },
        sat:
            SatCache {
                separation,
                kind,
                index_a: sat_a,
                index_b: sat_b,
                hit: _,
            },
    } = cache;
    if *count > 4 {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} invalid manifold or simplex count"
        )));
    }
    if !scalar_ok(*metric) || !scalar_ok(*separation) {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} sim contains invalid or non-finite float"
        )));
    }
    let Some((shape_a, shape_b)) = shapes else {
        return Ok(());
    };
    let count_a = shape_vertex_count(shape_a);
    let count_b = shape_vertex_count(shape_b);
    for i in 0..usize::from(*count) {
        if usize::from(simplex_a[i]) >= count_a || usize::from(simplex_b[i]) >= count_b {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} simplex cache index out of range"
            )));
        }
    }
    if let (Shape::Hull(ha), Shape::Hull(hb)) = (shape_a, shape_b) {
        use crate::narrow::manifold::SeparatingFeature;
        match SeparatingFeature::from_u8(*kind) {
            SeparatingFeature::FaceAxisA | SeparatingFeature::ManualFaceAxisA => {
                if usize::from(*sat_a) >= ha.planes.len() {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} SAT face A index out of range"
                    )));
                }
            }
            SeparatingFeature::FaceAxisB | SeparatingFeature::ManualFaceAxisB => {
                if usize::from(*sat_b) >= hb.planes.len() {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} SAT face B index out of range"
                    )));
                }
            }
            SeparatingFeature::EdgePairAxis | SeparatingFeature::ManualEdgePairAxis => {
                // Edge pairs read the edge and its twin at `index + 1`.
                if usize::from(*sat_a) + 1 >= ha.edges.len() || usize::from(*sat_b) + 1 >= hb.edges.len() {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} SAT edge index out of range"
                    )));
                }
            }
            SeparatingFeature::Invalid
            | SeparatingFeature::Backside
            | SeparatingFeature::ClosestPointsAxis => {}
        }
    }
    Ok(())
}

/// Checks a mesh contact cache: the query bounds are either the empty default or a valid box, the
/// entries are in strictly ascending triangle order (the merge in `update_triangle_cache` relies on
/// it), and each entry's warm start addresses real features. The triangle is proxy A (simplex
/// index below 3, SAT face 0 or edge below 3); `convex` is proxy B. Without the convex shape, only
/// the triangle side and a 4-vertex ceiling are checked.
fn validate_mesh_cache(
    mc: &MeshContactCache,
    cid: usize,
    convex: Option<&Shape>,
) -> Result<(), DetStateError> {
    let MeshContactCache {
        query_bounds,
        query_pose,
        triangle_cache,
    } = mc;
    let empty = MeshContactCache::default().query_bounds;
    if *query_bounds != empty && !aabb_is_valid(*query_bounds) {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} mesh cache bounds invalid"
        )));
    }
    // A stored pose is compared bit for bit against the next step's source pose, so it must be a
    // pose a step could have written: finite translation and a unit rotation.
    if let Some(pose) = query_pose
        && (!vec3_ok(pose.p) || !quat_is_unit(pose.q))
    {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} mesh cache query pose invalid"
        )));
    }
    if triangle_cache
        .windows(2)
        .any(|w| w[0].triangle_index >= w[1].triangle_index)
    {
        return Err(DetStateError::bad_value(format_args!(
            "contact {cid} mesh cache triangles not strictly ascending"
        )));
    }
    let convex_vertices = convex.map_or(4, shape_vertex_count);
    let hull = match convex {
        Some(Shape::Hull(h)) => Some(h),
        _ => None,
    };
    for entry in triangle_cache {
        validate_contact_cache(&entry.cache, cid, None)?;
        let s = &entry.cache.simplex;
        for i in 0..usize::from(s.count) {
            if usize::from(s.index_a[i]) >= 3 || usize::from(s.index_b[i]) >= convex_vertices {
                return Err(DetStateError::bad_value(format_args!(
                    "contact {cid} mesh cache simplex index out of range"
                )));
            }
        }
        if let Some(h) = hull {
            use crate::narrow::manifold::SeparatingFeature;
            let sat = &entry.cache.sat;
            let (a, b) = (usize::from(sat.index_a), usize::from(sat.index_b));
            let ok = match SeparatingFeature::from_u8(sat.kind) {
                SeparatingFeature::FaceAxisA | SeparatingFeature::ManualFaceAxisA => a == 0,
                SeparatingFeature::FaceAxisB | SeparatingFeature::ManualFaceAxisB => b < h.planes.len(),
                // Edge pairs read the hull edge and its twin at `index_b + 1`.
                SeparatingFeature::EdgePairAxis | SeparatingFeature::ManualEdgePairAxis => {
                    a < 3 && b + 1 < h.edges.len()
                }
                SeparatingFeature::Invalid
                | SeparatingFeature::Backside
                | SeparatingFeature::ClosestPointsAxis => true,
            };
            if !ok {
                return Err(DetStateError::bad_value(format_args!(
                    "contact {cid} mesh cache SAT index out of range"
                )));
            }
        }
    }
    Ok(())
}

fn validate_world_structure(world: &World) -> Result<(), DetStateError> {
    if world.bodies.len() > i32::MAX as usize
        || world.contacts.len() > MAX_CONTACT_SLOTS
        || world.islands.len() > i32::MAX as usize
        || world.sets.len() > i32::MAX as usize
    {
        return Err(DetStateError::bad_value("world array exceeds i32 index limit"));
    }
    if world.sets.len() < FIRST_SLEEPING_SET as usize {
        return Err(DetStateError::bad_value("world missing mandatory solver sets"));
    }
    for req in [STATIC_SET, DISABLED_SET, AWAKE_SET] {
        if !world.sets[req as usize].alive {
            return Err(DetStateError::bad_value(format_args!(
                "mandatory solver set {req} is not alive"
            )));
        }
    }
    if world.graph.colors.len() != GRAPH_COLOR_COUNT {
        return Err(DetStateError::bad_value("constraint graph color count mismatch"));
    }
    if world.graph.force_overflow != world.def.force_overflow {
        return Err(DetStateError::bad_value(
            "graph force_overflow disagrees with WorldDef",
        ));
    }

    validate_pool(
        &world.contact_ids,
        world.contacts.len(),
        |i| world.contacts[i].alive,
        "contact",
    )?;
    validate_pool(
        &world.island_ids,
        world.islands.len(),
        |i| world.islands[i].alive,
        "island",
    )?;
    validate_pool(
        &world.set_ids,
        world.sets.len(),
        |i| world.sets[i].alive,
        "solver_set",
    )?;

    for (idx, body) in world.bodies.iter().enumerate() {
        validate_body(body, idx, &world.sets, &world.islands, world.contacts.len())?;
    }

    let mut live_contacts = 0usize;
    for (cid, c) in world.contacts.iter().enumerate() {
        if !c.alive {
            validate_contact_sim(&c.sim, cid, None)?;
            if c.child_a != NULL
                || c.child_b != NULL
                || c.set_index != NULL
                || c.color_index != NULL
                || c.local_index != NULL
                || c.island_id != NULL
                || c.island_index != NULL
                || c.touching
                || c.edges
                    .iter()
                    .any(|e| e.body_id != NULL || e.prev_key != NULL || e.next_key != NULL)
            {
                return Err(DetStateError::bad_value(format_args!(
                    "dead contact {cid} has non-null links"
                )));
            }
            continue;
        }
        live_contacts += 1;
        let a = c.body_a();
        let b = c.body_b();
        if a < 0 || a as usize >= world.bodies.len() || b < 0 || b as usize >= world.bodies.len() || a == b {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} invalid body pair ({a}, {b})"
            )));
        }
        let body_a = &world.bodies[a as usize];
        let body_b = &world.bodies[b as usize];
        let (Some(shape_a), Some(shape_b)) = (
            contact_side_shape(body_a, c.child_a),
            contact_side_shape(body_b, c.child_b),
        ) else {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} child indices ({}, {}) do not match its bodies' shapes",
                c.child_a, c.child_b
            )));
        };
        validate_contact_sim(&c.sim, cid, Some((shape_a, shape_b)))?;
        // The step turns the transition flags into island links and clears them before it returns, and
        // it takes "was touching" from the sim flag. A disagreement with `touching` would unlink a
        // contact no island holds, or link one twice.
        if c.sim.flags & (SIM_DISJOINT | SIM_STARTED_TOUCHING | SIM_STOPPED_TOUCHING) != 0
            || c.sim.touching() != c.touching
        {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} sim flags {:#x} disagree with touching {}",
                c.sim.flags, c.touching
            )));
        }
        if !body_a.is_dynamic() && !body_b.is_dynamic() {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} has no dynamic body"
            )));
        }
        if shape_a.kind() < shape_b.kind() {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} shapes out of pair-table order"
            )));
        }
        if c.set_index < DISABLED_SET
            || c.set_index as usize >= world.sets.len()
            || !world.sets[c.set_index as usize].alive
        {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} set_index {} out of range",
                c.set_index
            )));
        }
        if c.color_index != NULL {
            if c.color_index < 0
                || c.color_index as usize >= GRAPH_COLOR_COUNT
                || c.set_index != AWAKE_SET
                || !c.touching
                || c.local_index < 0
                || c.local_index as usize >= world.graph.colors[c.color_index as usize].contacts.len()
            {
                return Err(DetStateError::bad_value(format_args!(
                    "contact {cid} invalid graph color placement"
                )));
            }
        } else if c.local_index < 0
            || c.local_index as usize >= world.sets[c.set_index as usize].contacts.len()
        {
            return Err(DetStateError::bad_value(format_args!(
                "contact {cid} local_index {} out of range for set {}",
                c.local_index, c.set_index
            )));
        }
        if c.touching {
            if c.sim.manifold_count == 0 || c.sim.manifolds().iter().any(|m| m.point_count == 0) {
                return Err(DetStateError::bad_value(format_args!(
                    "touching contact {cid} has empty manifold"
                )));
            }
            if c.island_id < 0
                || c.island_id as usize >= world.islands.len()
                || !world.islands[c.island_id as usize].alive
                || c.island_index < 0
                || c.island_index as usize >= world.islands[c.island_id as usize].contacts.len()
            {
                return Err(DetStateError::bad_value(format_args!(
                    "touching contact {cid} has invalid island link"
                )));
            }
            // Two contacts naming one slot would each pass the range check, and the island lists
            // only one of them.
            let island = &world.islands[c.island_id as usize];
            if island.contacts[c.island_index as usize].contact_id != cid as i32 {
                return Err(DetStateError::bad_value(format_args!(
                    "touching contact {cid} island_index {} names another contact of island {}",
                    c.island_index, c.island_id
                )));
            }
            if [body_a, body_b]
                .iter()
                .any(|b| b.body_type != BodyType::Static && b.island_id != c.island_id)
            {
                return Err(DetStateError::bad_value(format_args!(
                    "touching contact {cid} island_id {} is not its bodies' island",
                    c.island_id
                )));
            }
            if c.set_index != island.set_index {
                return Err(DetStateError::bad_value(format_args!(
                    "touching contact {cid} set_index {} differs from its island's set {}",
                    c.set_index, island.set_index
                )));
            }
        } else {
            if c.sim.manifold_count != 0 {
                return Err(DetStateError::bad_value(format_args!(
                    "non-touching contact {cid} has a manifold"
                )));
            }
            if c.island_id != NULL || c.island_index != NULL {
                return Err(DetStateError::bad_value(format_args!(
                    "non-touching contact {cid} still linked to island"
                )));
            }
            // Updated every step while either body is awake, parked in the disabled set otherwise.
            let either_awake = body_a.set_index == AWAKE_SET || body_b.set_index == AWAKE_SET;
            let expected = if either_awake { AWAKE_SET } else { DISABLED_SET };
            if c.set_index != expected {
                return Err(DetStateError::bad_value(format_args!(
                    "non-touching contact {cid} set_index {} should be {expected}",
                    c.set_index
                )));
            }
        }
        for (
            edge,
            &ContactEdge {
                body_id,
                prev_key,
                next_key,
            },
        ) in c.edges.iter().enumerate()
        {
            let self_key = ((cid as i32) << 1) | edge as i32;
            if prev_key == NULL {
                if world.bodies[body_id as usize].head_contact_key != self_key {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} edge {edge} has null prev_key but is not body {body_id}'s head"
                    )));
                }
            } else {
                if prev_key < 0 || (prev_key >> 1) as usize >= world.contacts.len() {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} edge {edge} prev_key {prev_key} out of range"
                    )));
                }
                let prev = &world.contacts[(prev_key >> 1) as usize];
                if !prev.alive || prev.edges[(prev_key & 1) as usize].next_key != self_key {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} edge {edge} prev link broken"
                    )));
                }
            }
            if next_key != NULL {
                if next_key < 0 || (next_key >> 1) as usize >= world.contacts.len() {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} edge {edge} next_key {next_key} out of range"
                    )));
                }
                let next = &world.contacts[(next_key >> 1) as usize];
                if !next.alive || next.edges[(next_key & 1) as usize].prev_key != self_key {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact {cid} edge {edge} next link broken"
                    )));
                }
            }
        }
    }

    let mut live_islands = 0usize;
    for (iid, isl) in world.islands.iter().enumerate() {
        if !isl.alive {
            if isl.set_index != NULL
                || isl.local_index != NULL
                || !isl.bodies.is_empty()
                || !isl.contacts.is_empty()
                || isl.constraint_remove_count != 0
            {
                return Err(DetStateError::bad_value(format_args!(
                    "dead island {iid} has non-empty state"
                )));
            }
            continue;
        }
        live_islands += 1;
        if isl.set_index < AWAKE_SET
            || isl.set_index as usize >= world.sets.len()
            || !world.sets[isl.set_index as usize].alive
            || isl.local_index < 0
            || isl.local_index as usize >= world.sets[isl.set_index as usize].islands.len()
            || !(0..=crate::island::MAX_REMOVE_COUNT).contains(&isl.constraint_remove_count)
        {
            return Err(DetStateError::bad_value(format_args!(
                "island {iid} has invalid set placement or remove count"
            )));
        }
        for (pos, &b) in isl.bodies.iter().enumerate() {
            if b < 0 || b as usize >= world.bodies.len() {
                return Err(DetStateError::bad_value(format_args!(
                    "island {iid} body {b} out of range"
                )));
            }
            let body = &world.bodies[b as usize];
            if body.island_id != iid as i32 || body.island_index != pos as i32 {
                return Err(DetStateError::bad_value(format_args!(
                    "island {iid} body {b} back-link mismatch"
                )));
            }
        }
        for (pos, link) in isl.contacts.iter().enumerate() {
            if link.contact_id < 0 || link.contact_id as usize >= world.contacts.len() {
                return Err(DetStateError::bad_value(format_args!(
                    "island {iid} contact {} out of range",
                    link.contact_id
                )));
            }
            let c = &world.contacts[link.contact_id as usize];
            if !c.alive
                || !c.touching
                || c.island_id != iid as i32
                || c.island_index != pos as i32
                || link.body_a != c.body_a()
                || link.body_b != c.body_b()
            {
                return Err(DetStateError::bad_value(format_args!(
                    "island {iid} contact link {} mismatch",
                    link.contact_id
                )));
            }
        }
    }

    let mut set_bodies_total = 0usize;
    let mut set_contacts_total = 0usize;
    let mut set_islands_total = 0usize;
    for (sid, set) in world.sets.iter().enumerate() {
        if !set.alive {
            if !set.bodies.is_empty() || !set.contacts.is_empty() || !set.islands.is_empty() {
                return Err(DetStateError::bad_value(format_args!(
                    "dead solver set {sid} has entries"
                )));
            }
            continue;
        }
        set_bodies_total += set.bodies.len();
        set_contacts_total += set.contacts.len();
        set_islands_total += set.islands.len();
        for (pos, &b) in set.bodies.iter().enumerate() {
            if b < 0 || b as usize >= world.bodies.len() {
                return Err(DetStateError::bad_value(format_args!(
                    "solver set {sid} body {b} out of range"
                )));
            }
            // With dead slots in the body array, the set lists must name only live bodies that
            // point back at the same entry.
            let body = &world.bodies[b as usize];
            if !body.alive || body.set_index != sid as i32 || body.local_index != pos as i32 {
                return Err(DetStateError::bad_value(format_args!(
                    "solver set {sid} body {b} back-link mismatch"
                )));
            }
        }
        for &c in &set.contacts {
            if c < 0 || c as usize >= world.contacts.len() {
                return Err(DetStateError::bad_value(format_args!(
                    "solver set {sid} contact {c} out of range"
                )));
            }
        }
        for &i in &set.islands {
            if i < 0 || i as usize >= world.islands.len() {
                return Err(DetStateError::bad_value(format_args!(
                    "solver set {sid} island {i} out of range"
                )));
            }
        }
    }

    let mut graph_contacts_total = 0usize;
    for (color_id, color) in world.graph.colors.iter().enumerate() {
        graph_contacts_total += color.contacts.len();
        for &c in &color.contacts {
            if c < 0 || c as usize >= world.contacts.len() {
                return Err(DetStateError::bad_value(format_args!(
                    "graph color {color_id} contact {c} out of range"
                )));
            }
        }
        validate_bitset_bounds(&color.body_set, world.bodies.len(), color_id)?;
    }

    if set_bodies_total != world.bodies.iter().filter(|b| b.alive).count() {
        return Err(DetStateError::bad_value("solver set body count != total bodies"));
    }
    if set_islands_total != live_islands {
        return Err(DetStateError::bad_value(
            "solver set island count != live islands",
        ));
    }
    if set_contacts_total + graph_contacts_total != live_contacts {
        return Err(DetStateError::bad_value(
            "solver set + graph contact count != live contacts",
        ));
    }
    if world.split_island_id != NULL {
        let id = world.split_island_id;
        if id < 0
            || id as usize >= world.islands.len()
            || !world.islands[id as usize].alive
            || world.islands[id as usize].set_index != AWAKE_SET
        {
            return Err(DetStateError::bad_value(format_args!(
                "split_island_id {id} is not a live awake island"
            )));
        }
    }
    if world.graph.colors[OVERFLOW_INDEX]
        .body_set
        .trimmed()
        .iter()
        .any(|&w| w != 0)
    {
        return Err(DetStateError::bad_value("overflow color body_set is non-empty"));
    }

    links::validate_joint_bodies(world)?;
    world.validate().map_err(DetStateError::bad_value)?;
    links::validate_links(world)
}

type DisplacementLists = (Vec<(i32, HeightDeltaEdit)>, Vec<(BodyId, DirtyCell)>);

fn load_displacement(r: &mut DetReader<'_>) -> Result<DisplacementLists, DetStateError> {
    let edit_count = r.length()?;
    let mut edits = Vec::with_capacity(edit_count.min(256));
    for _ in 0..edit_count {
        let body_id = r.i32()?;
        edits.push((body_id, HeightDeltaEdit::load(r)?));
    }
    let dirty_count = r.length()?;
    let mut dirty = Vec::with_capacity(dirty_count.min(4096));
    for _ in 0..dirty_count {
        let body_id = BodyId::from_raw(r.i32()?);
        let col = r.u32()?;
        let row = r.u32()?;
        dirty.push((body_id, DirtyCell { col, row }));
    }
    Ok((edits, dirty))
}

/// Queued edits must target height-field bodies (as `World::queue_displacement_edit` enforces)
/// and the dirty-cell list must be strictly ascending, as the displacement stage leaves it.
fn validate_displacement(world: &World) -> Result<(), DetStateError> {
    let is_height_field = |index: i32| {
        usize::try_from(index)
            .ok()
            .and_then(|i| world.bodies.get(i))
            .is_some_and(|b| matches!(b.shape.geometry.as_ref(), Shape::HeightField(_)))
    };
    if world
        .pending_displacement_edits
        .iter()
        .any(|&(id, _)| !is_height_field(id))
    {
        return Err(DetStateError::bad_value(
            "displacement edit targets a non-height-field body",
        ));
    }
    if world
        .last_dirty_cells
        .iter()
        .any(|&(id, _)| !is_height_field(id.raw()))
        || world.last_dirty_cells.windows(2).any(|p| p[0] >= p[1])
    {
        return Err(DetStateError::bad_value(
            "dirty cells not strictly ascending height-field cells",
        ));
    }
    Ok(())
}

fn validate_bitset_bounds(bits: &BitSet, body_count: usize, color_id: usize) -> Result<(), DetStateError> {
    let words = bits.trimmed();
    if let Some(&last_word) = words.last() {
        let max_bit = (words.len() - 1) * 64 + (63 - last_word.leading_zeros() as usize);
        if max_bit >= body_count {
            return Err(DetStateError::bad_value(format_args!(
                "graph color {color_id} body_set bit {max_bit} >= body count {body_count}"
            )));
        }
    }
    Ok(())
}

/// Folds a pair key into the state hash. A key with both children `NULL` mixes the version-2
/// `(lo << 32) | hi` word, so worlds without compounds keep their version-2 hashes; a child key
/// mixes a marker word that no version-2 key can equal (a body id never reaches `u32::MAX`), then
/// all four parts.
fn hash_pair_key((body_a, child_a, body_b, child_b): PairKey, mix: &mut Mix) {
    if child_a == NULL && child_b == NULL {
        mix.u64((u64::from(body_a as u32) << 32) | u64::from(body_b as u32));
    } else {
        mix.u64(u64::MAX);
        for v in [body_a, child_a, body_b, child_b] {
            mix.u64(i64::from(v) as u64);
        }
    }
}

impl StateHash for World {
    /// Every piece of state a step reads: world physics settings (excluding `Mode`), step counter,
    /// bodies, contacts, contact free-list, sorted pair keys, islands, island free-list, solver
    /// sets, set free-list, constraint graph and pending island split.
    ///
    /// Derived state (`broad`, `last_stats`, `fast_bodies`) and the local execution `Mode` are
    /// excluded, so [`Mode::Strict`] and [`Mode::Fast`] hash identically at every step.
    fn hash_into(&self, mix: &mut Mix) {
        let _span = tracing::trace_span!("world_snapshot.hash").entered();
        let World {
            def,
            bodies,
            contacts,
            contact_ids,
            pairs,
            islands,
            island_ids,
            sets,
            set_ids,
            graph,
            split_island_id,
            step_count,
            pending_displacement_edits,
            last_dirty_cells,
            ccd_sensor_hits,
            ccd_hit_events,
            joints,
            joint_islands,
            schedule,
            body_ids,
            sensors,
            events,
            contact_recycle_distance,
            pending_asleep,
            articulations,
            // Derived: rebuilt or reset on restore and never hashed (ADR-14304).
            no_collide_pairs: _,
            schedule_scratch: _,
            hit_candidates: _,
            sensor_candidates: _,
            sensor_prefix_max_x: _,
            sensor_changed: _,
            collide_ids: _,
            collide_flagged: _,
            last_stats: _,
            last_used_wide_solver: _,
            last_wide_constraints: _,
            last_ccd_stats: _,
            fast_bodies: _,
            broad: _,
            // Local callbacks and a test-only ordering switch, not simulation state.
            custom_filter: _,
            pre_solve: _,
            reverse_ccd_order: _,
            // Local execution settings and solver scratch: never state (ADR-14730).
            exec: _,
            stage_clock: _,
            stage_times: _,
            solver_scratch: _,
            step_scratch: _,
            // Local output across a host frame's steps.
            frame: _,
            // The capture observer is a local tap, not simulation state.
            capture: _,
        } = self;

        hash_world_def(def, mix);
        mix.u64(*step_count);
        mix.u64(bodies.len() as u64);
        for b in bodies {
            b.hash_into(mix);
        }
        mix.u64(contacts.len() as u64);
        for c in contacts {
            c.hash_into(mix);
        }
        contact_ids.hash_into(mix);
        pairs.with_sorted_keys(|sorted_pairs| {
            mix.u64(sorted_pairs.len() as u64);
            for &key in sorted_pairs {
                hash_pair_key(key, mix);
            }
        });
        mix.u64(islands.len() as u64);
        for i in islands {
            i.hash_into(mix);
        }
        island_ids.hash_into(mix);
        mix.u64(sets.len() as u64);
        for s in sets {
            s.hash_into(mix);
        }
        set_ids.hash_into(mix);
        graph.hash_into(mix);
        mix.u64(i64::from(*split_island_id) as u64);
        // Folded only when present, so joint-free worlds keep their hashes.
        if !joints.joints.is_empty() {
            joints.hash_into(mix);
            mix.u64(joint_islands.len() as u64);
            for &(island_id, local) in joint_islands {
                mix.u64(i64::from(island_id) as u64);
                mix.u64(i64::from(local) as u64);
            }
        }
        // Folded only when non-empty, so worlds without displacement keep their hashes.
        if !pending_displacement_edits.is_empty() {
            mix.u64(0x5744_4544_4954);
            mix.u64(pending_displacement_edits.len() as u64);
            for (body_id, edit) in pending_displacement_edits {
                mix.u64(i64::from(*body_id) as u64);
                edit.hash_into(mix);
            }
        }
        if !last_dirty_cells.is_empty() {
            mix.u64(0x5744_4449_5254);
            mix.u64(last_dirty_cells.len() as u64);
            for &(body_id, cell) in last_dirty_cells {
                mix.u64(i64::from(body_id.raw()) as u64);
                mix.u64(u64::from(cell.col));
                mix.u64(u64::from(cell.row));
            }
        }
        // Folded only when present, so worlds without continuous-collision state keep their hashes.
        if has_ccd_state(bodies, ccd_sensor_hits, ccd_hit_events) {
            mix.u64(0x5333_4343_4453_5441);
            for b in bodies {
                b.hash_ccd_state(mix);
            }
            mix.u64(ccd_sensor_hits.len() as u64);
            for hit in ccd_sensor_hits {
                hit.hash_into(mix);
            }
            mix.u64(ccd_hit_events.len() as u64);
            for event in ccd_hit_events {
                event.hash_into(mix);
            }
        }
        // Folds nothing for a default schedule, so unscheduled worlds keep their hashes.
        schedule.hash_into(mix);
        // Event and sensor state are folded only when present, so event-free worlds and worlds
        // with idle sensors keep their hashes.
        if has_event_state(def, body_ids, bodies, events) {
            mix.u64(0x4556_5453_5354_4154);
            mix.f32(def.hit_event_threshold);
            body_ids.hash_into(mix);
            for b in bodies {
                b.hash_event_metadata(mix);
            }
            events.hash_pending_into(mix);
        }
        if has_sensor_state(bodies, sensors) {
            mix.u64(0x534E_5352_5354_4154);
            mix.u64(sensors.len() as u64);
            for sensor in sensors {
                sensor.hash_into(mix);
            }
        }
        // Folded only when present, so worlds that never set the world-complete fields keep their
        // hashes.
        if has_complete_state(bodies, *contact_recycle_distance) {
            mix.u64(0x5743_4d50_4c45_5445);
            mix.f32(*contact_recycle_distance);
            for b in bodies {
                b.hash_complete_state(mix);
            }
        }
        // Folded only when present, so worlds without query-only shapes or query geometry keep
        // their hashes.
        if has_query_state(bodies) {
            mix.u64(0x5147_454F_4D45_5452);
            for b in bodies {
                b.shape.hash_query_state(mix);
            }
        }
        // Sleep and mass-source state is folded only when present, so worlds that use none of it
        // keep their hashes.
        if has_sleep_mass_state(bodies, pending_asleep, events) {
            mix.u64(0x534C_4D53_5354_4154);
            for (i, b) in bodies.iter().enumerate() {
                if b.has_mass_scale_state() {
                    mix.u64(i as u64);
                    b.hash_mass_scale_state(mix);
                }
            }
            mix.u64(u64::MAX);
            mix.u64(pending_asleep.len() as u64);
            for &id in pending_asleep {
                mix.u64(i64::from(id) as u64);
            }
            events.hash_pending_sleep_into(mix);
        }
        // Dominance is folded only when a live body is non-zero, so default worlds keep their hashes.
        if has_dominance_state(bodies) {
            mix.u64(0x444F_4D4E_5354_4154);
            for (i, b) in bodies.iter().enumerate() {
                if b.alive && b.dominance != 0 {
                    mix.u64(i as u64);
                    mix.u64(u64::from(b.dominance.cast_unsigned()));
                }
            }
        }
        // Planar configuration is folded only when enabled, so non-planar worlds keep their hashes.
        if let Some(planar) = def.planar {
            mix.u64(0x504C_4E52_5354_4154);
            mix.f32(planar.slab);
        }
        // Articulations are folded only when the world ever held one, as their saved bytes.
        if !articulations.is_empty() {
            mix.u64(0x4152_5443_5354_4154);
            let mut w = DetWriter::new();
            articulations.save(&mut w);
            mix.bytes(w.as_bytes());
        }
    }
}

/// Read the [`TAG_PLANAR`] section (`slab` thickness in metres).
fn load_planar(r: &mut DetReader<'_>) -> Result<PlanarDef, DetStateError> {
    let slab = r.f32()?;
    let planar = PlanarDef::new(slab);
    if !scalar_ok(slab) || !planar.is_valid() {
        return Err(DetStateError::bad_value(
            "planar slab must be finite and positive",
        ));
    }
    Ok(planar)
}

/// Whether any live body has a non-zero dominance group.
fn has_dominance_state(bodies: &[Body]) -> bool {
    bodies.iter().any(|b| b.alive && b.dominance != 0)
}

/// Read the [`TAG_DOMINANCE`] section: `(body index, group bits)` pairs in strictly ascending
/// index order. A zero group, a dead body, or an empty section is rejected.
fn load_dominance(r: &mut DetReader<'_>, bodies: &mut [Body]) -> Result<(), DetStateError> {
    let entries = r.length()?;
    let mut prev: Option<usize> = None;
    for _ in 0..entries {
        let index = r.u32()? as usize;
        if index >= bodies.len() || prev.is_some_and(|p| index <= p) || !bodies[index].alive {
            return Err(DetStateError::bad_value(
                "dominance entry index out of range, dead, or not ascending",
            ));
        }
        prev = Some(index);
        let dominance = i8::from_ne_bytes([r.u8()?]);
        if dominance == 0 {
            return Err(DetStateError::bad_value("dominance entry holds only defaults"));
        }
        bodies[index].dominance = dominance;
    }
    Ok(())
}

/// Whether the world carries sleep or mass-source state a world that never used it lacks: a body
/// with a scale, base geometry or a mass source its live mass does not imply, a start-asleep body
/// awaiting its first contact update, or sleep and wake events staged for the next step.
fn has_sleep_mass_state(bodies: &[Body], pending_asleep: &[i32], events: &EventBuffers) -> bool {
    !pending_asleep.is_empty()
        || events.has_pending_sleep_events()
        || bodies.iter().any(Body::has_mass_scale_state)
}

/// The contact hit-event threshold of a fresh [`WorldDef`] (Box3D's `hitEventThreshold`).
const DEFAULT_HIT_EVENT_THRESHOLD: f32 = 1.0;

/// Whether the world carries event state a fresh world lacks: a non-default hit threshold, a
/// body slot free list or allocation cursor that differs from appending, per-body event metadata,
/// or end events queued for the next step.
fn has_event_state(def: &WorldDef, body_ids: &IdPool, bodies: &[Body], events: &EventBuffers) -> bool {
    def.hit_event_threshold.to_bits() != DEFAULT_HIT_EVENT_THRESHOLD.to_bits()
        || !body_ids.free.is_empty()
        || i64::from(body_ids.next) != bodies.len() as i64
        || bodies.iter().any(Body::has_event_metadata)
        || events.has_pending_end_events()
}

/// Read the [`TAG_SLEEP_MASS`] section body: per-body entries in strictly ascending body index,
/// the start-asleep list (strictly ascending ids of live bodies in sleeping sets), then the staged
/// sleep and wake events. Returns the start-asleep list.
fn load_sleep_mass(
    r: &mut DetReader<'_>,
    bodies: &mut [Body],
    sets: &[SolverSet],
    events: &mut EventBuffers,
) -> Result<Vec<i32>, DetStateError> {
    let entries = r.length()?;
    let mut prev: Option<usize> = None;
    for _ in 0..entries {
        let index = r.u32()? as usize;
        if index >= bodies.len() || prev.is_some_and(|p| index <= p) {
            return Err(DetStateError::bad_value(
                "mass entry index out of range or not ascending",
            ));
        }
        prev = Some(index);
        let body = &mut bodies[index];
        body.load_mass_scale_state(r)?;
        if !body.has_mass_scale_state() {
            return Err(DetStateError::bad_value("mass entry holds only defaults"));
        }
    }
    let pending_asleep = r.seq(|r| r.i32())?;
    let mut prev: Option<i32> = None;
    for &id in &pending_asleep {
        let ok = usize::try_from(id)
            .ok()
            .and_then(|i| bodies.get(i))
            .is_some_and(|b| {
                b.alive
                    && b.set_index >= FIRST_SLEEPING_SET
                    && sets.get(b.set_index as usize).is_some_and(|s| s.alive)
            });
        if !ok || prev.is_some_and(|p| id <= p) {
            return Err(DetStateError::bad_value(
                "start-asleep body is not a live sleeping body or ids not ascending",
            ));
        }
        prev = Some(id);
    }
    events.load_pending_sleep(r)?;
    Ok(pending_asleep)
}

/// The sensor list restore builds when no sensor section is present: one overlap-free sensor per
/// live sensor body, in body index order.
fn default_sensors(bodies: &[Body]) -> Vec<Sensor> {
    bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| b.alive && b.shape.is_sensor)
        .map(|(i, b)| {
            Sensor::new(
                ShapeId::new(i as u32, b.shape.generation),
                BodyId::from_raw(i as i32),
                b.shape.user_data,
            )
        })
        .collect()
}

/// Whether `sensors` differs from [`default_sensors`] of `bodies`.
fn has_sensor_state(bodies: &[Body], sensors: &[Sensor]) -> bool {
    let mut defaults = bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| b.alive && b.shape.is_sensor);
    for sensor in sensors {
        let Some((i, b)) = defaults.next() else {
            return true;
        };
        if !sensor.overlaps2.is_empty()
            || sensor.sensor_shape_id != ShapeId::new(i as u32, b.shape.generation)
            || sensor.sensor_body_id != BodyId::from_raw(i as i32)
            || sensor.sensor_user_data != b.shape.user_data
        {
            return true;
        }
    }
    defaults.next().is_some()
}

/// Check a restored body slot pool: the cursor matches the slot count and every free slot is a
/// distinct dead slot.
fn validate_body_ids(body_ids: &IdPool, bodies: &[Body]) -> Result<(), DetStateError> {
    if i64::from(body_ids.next) != bodies.len() as i64 {
        return Err(DetStateError::bad_value(
            "body slot cursor differs from the slot count",
        ));
    }
    let mut seen = BTreeSet::new();
    for &id in &body_ids.free {
        let dead = usize::try_from(id)
            .ok()
            .and_then(|i| bodies.get(i))
            .is_some_and(|b| !b.alive);
        if !dead || !seen.insert(id) {
            return Err(DetStateError::bad_value(format_args!(
                "invalid free body slot {id}"
            )));
        }
    }
    Ok(())
}

/// Point every sensor body at its entry in `sensors`, rejecting a list that does not name each
/// live sensor body exactly once.
fn link_sensors(bodies: &mut [Body], sensors: &[Sensor]) -> Result<(), DetStateError> {
    for (index, sensor) in sensors.iter().enumerate() {
        let b = sensor.sensor_body_id.raw();
        let body = usize::try_from(b)
            .ok()
            .and_then(|i| bodies.get_mut(i))
            .filter(|body| body.alive && body.shape.is_sensor && body.shape.sensor_index == NULL)
            .ok_or_else(|| DetStateError::bad_value(format_args!("sensor {index} names invalid body {b}")))?;
        if sensor.sensor_shape_id != ShapeId::new(b as u32, body.shape.generation) {
            return Err(DetStateError::bad_value(format_args!(
                "sensor {index} shape id differs from its body"
            )));
        }
        body.shape.sensor_index = index as i32;
    }
    if bodies
        .iter()
        .any(|b| b.alive && b.shape.is_sensor && b.shape.sensor_index == NULL)
    {
        return Err(DetStateError::bad_value(
            "live sensor body missing from the sensor list",
        ));
    }
    Ok(())
}

/// Whether the world carries world-complete state: a non-default contact recycling distance, or a
/// body with motion locks or user data.
fn has_complete_state(bodies: &[Body], contact_recycle_distance: f32) -> bool {
    contact_recycle_distance.to_bits() != CONTACT_RECYCLE_DISTANCE.to_bits()
        || bodies.iter().any(Body::has_non_default_complete_state)
}

/// Whether any body is query-only or carries complex query geometry.
fn has_query_state(bodies: &[Body]) -> bool {
    bodies.iter().any(|b| b.shape.has_query_state())
}

/// Whether the world carries joint state: a joint slot or a body in a nonzero collision group.
fn has_joint_state(bodies: &[Body], joints: &JointSet) -> bool {
    !joints.joints.is_empty() || bodies.iter().any(|b| b.collision_group != 0)
}

fn save_joint_link(w: &mut DetWriter, link: &JointLink) {
    let JointLink {
        joint_id,
        body_a,
        body_b,
    } = *link;
    w.i32(joint_id);
    w.i32(body_a);
    w.i32(body_b);
}

fn load_joint_link(r: &mut DetReader<'_>) -> Result<JointLink, DetStateError> {
    Ok(JointLink {
        joint_id: r.i32()?,
        body_a: r.i32()?,
        body_b: r.i32()?,
    })
}

/// Body pairs a joint keeps from colliding: every filter joint and every joint without
/// `collide_connected`, as `(low, high)` body indices.
fn no_collide_pairs_of(joints: &JointSet) -> BTreeSet<(i32, i32)> {
    joints
        .joints
        .iter()
        .flatten()
        .filter(|j| !j.collide_connected || matches!(j.kind, JointKind::Filter))
        .map(|j| {
            if j.body_a < j.body_b {
                (j.body_a, j.body_b)
            } else {
                (j.body_b, j.body_a)
            }
        })
        .collect()
}

fn has_ccd_state(
    bodies: &[Body],
    sensor_hits: &[ContinuousSensorHit],
    hit_events: &[ContinuousHitEvent],
) -> bool {
    !sensor_hits.is_empty() || !hit_events.is_empty() || bodies.iter().any(Body::has_non_default_ccd_state)
}

impl DetState for World {
    const STATE_TAG: [u8; 8] = *b"phyworld";
    const STATE_VERSION: u32 = WORLD_SNAPSHOT_VERSION;

    fn save(&self, w: &mut DetWriter) {
        let _span = tracing::trace_span!("world_snapshot.save").entered();
        let World {
            def,
            bodies,
            contacts,
            contact_ids,
            pairs,
            islands,
            island_ids,
            sets,
            set_ids,
            graph,
            split_island_id,
            step_count,
            pending_displacement_edits,
            last_dirty_cells,
            ccd_sensor_hits,
            ccd_hit_events,
            joints,
            joint_islands,
            schedule,
            body_ids,
            sensors,
            events,
            contact_recycle_distance,
            pending_asleep,
            articulations,
            // Derived: rebuilt or reset on restore and never saved (ADR-14304).
            no_collide_pairs: _,
            schedule_scratch: _,
            hit_candidates: _,
            sensor_candidates: _,
            sensor_prefix_max_x: _,
            sensor_changed: _,
            collide_ids: _,
            collide_flagged: _,
            last_stats: _,
            last_used_wide_solver: _,
            last_wide_constraints: _,
            last_ccd_stats: _,
            fast_bodies: _,
            broad: _,
            // Local callbacks and a test-only ordering switch, not simulation state.
            custom_filter: _,
            pre_solve: _,
            reverse_ccd_order: _,
            // Local execution settings and solver scratch: never state (ADR-14730).
            exec: _,
            stage_clock: _,
            stage_times: _,
            solver_scratch: _,
            step_scratch: _,
            // Local output across a host frame's steps.
            frame: _,
            // The capture observer is a local tap, not simulation state.
            capture: _,
        } = self;

        let has_displacement = !pending_displacement_edits.is_empty() || !last_dirty_cells.is_empty();
        w.u32(WORLD_SNAPSHOT_VERSION);
        let has_ccd = has_ccd_state(bodies, ccd_sensor_hits, ccd_hit_events);
        let has_joints = has_joint_state(bodies, joints);
        let has_schedule = !schedule.is_default();
        let has_events = has_event_state(def, body_ids, bodies, events);
        let has_sensors = has_sensor_state(bodies, sensors);
        let has_complete = has_complete_state(bodies, *contact_recycle_distance);
        let has_query = has_query_state(bodies);
        let has_sleep_mass = has_sleep_mass_state(bodies, pending_asleep, events);
        let has_dominance = has_dominance_state(bodies);
        let has_planar = def.planar.is_some();
        let has_articulations = !articulations.is_empty();
        w.u32(
            (SECTION_TAGS.len()
                + usize::from(has_displacement)
                + usize::from(has_ccd)
                + usize::from(has_joints)
                + usize::from(has_schedule)
                + usize::from(has_events)
                + usize::from(has_sensors)
                + usize::from(has_complete)
                + usize::from(has_query)
                + usize::from(has_sleep_mass)
                + usize::from(has_dominance)
                + usize::from(has_planar)
                + usize::from(has_articulations)) as u32,
        );
        write_section(w, TAG_WORLD_DEF, |w| save_world_def(def, w));
        write_section(w, TAG_STEP, |w| {
            w.u64(*step_count);
            w.i32(*split_island_id);
        });
        write_section(w, TAG_BODIES, |w| w.seq(bodies, |w, b| b.save(w)));
        write_section(w, TAG_CONTACTS, |w| {
            w.seq(contacts, |w, c| c.save(w));
            contact_ids.save(w);
        });
        write_section(w, TAG_PAIRS, |w| {
            pairs.with_sorted_keys(|sorted_pairs| {
                w.length(sorted_pairs.len());
                for &(body_a, child_a, body_b, child_b) in sorted_pairs {
                    for v in [body_a, child_a, body_b, child_b] {
                        w.i32(v);
                    }
                }
            });
        });
        write_section(w, TAG_ISLANDS, |w| {
            w.seq(islands, |w, i| i.save(w));
            island_ids.save(w);
        });
        write_section(w, TAG_SOLVER_SETS, |w| {
            w.seq(sets, |w, s| s.save(w));
            set_ids.save(w);
        });
        write_section(w, TAG_GRAPH, |w| graph.save(w));
        if has_displacement {
            write_section(w, TAG_DISPLACEMENT, |w| {
                w.length(pending_displacement_edits.len());
                for (body_id, edit) in pending_displacement_edits {
                    w.i32(*body_id);
                    edit.save(w);
                }
                w.length(last_dirty_cells.len());
                for &(body_id, cell) in last_dirty_cells {
                    w.i32(body_id.raw());
                    w.u32(cell.col);
                    w.u32(cell.row);
                }
            });
        }
        if has_ccd {
            write_section(w, TAG_CCD, |w| {
                for b in bodies {
                    b.save_ccd_state(w);
                }
                w.seq(ccd_sensor_hits, |w, h| h.save(w));
                w.seq(ccd_hit_events, |w, e| e.save(w));
            });
        }
        if has_joints {
            write_section(w, TAG_JOINTS, |w| {
                for b in bodies {
                    w.i32(b.collision_group);
                }
                joints.save(w);
                w.seq(joint_islands, |w, &(island_id, local)| {
                    w.i32(island_id);
                    w.i32(local);
                });
                for island in islands {
                    w.seq(&island.joints, save_joint_link);
                }
                for set in sets {
                    w.seq(&set.joints, |w, v| w.i32(*v));
                }
            });
        }
        if has_schedule {
            write_section(w, TAG_SCHEDULE, |w| schedule.save(w));
        }
        if has_events {
            write_section(w, TAG_EVENTS, |w| {
                w.f32(def.hit_event_threshold);
                body_ids.save(w);
                for b in bodies {
                    b.save_event_state(w);
                }
                events.save_pending(w);
            });
        }
        if has_sensors {
            write_section(w, TAG_SENSORS, |w| {
                w.seq(sensors, |w, s| DetState::save(s, w));
            });
        }
        if has_complete {
            write_section(w, TAG_WORLD_COMPLETE, |w| {
                w.f32(*contact_recycle_distance);
                for b in bodies {
                    b.save_complete_state(w);
                }
            });
        }
        if has_query {
            write_section(w, TAG_QUERY_GEOMETRY, |w| {
                for b in bodies {
                    b.shape.save_query_state(w);
                }
            });
        }
        if has_sleep_mass {
            write_section(w, TAG_SLEEP_MASS, |w| {
                let entries = bodies.iter().filter(|b| b.has_mass_scale_state()).count();
                w.u32(entries as u32);
                for (i, b) in bodies.iter().enumerate() {
                    if b.has_mass_scale_state() {
                        w.u32(i as u32);
                        b.save_mass_scale_state(w);
                    }
                }
                w.seq(pending_asleep, |w, &id| w.i32(id));
                events.save_pending_sleep(w);
            });
        }
        if has_dominance {
            write_section(w, TAG_DOMINANCE, |w| {
                let entries = bodies.iter().filter(|b| b.alive && b.dominance != 0).count();
                w.u32(entries as u32);
                for (i, b) in bodies.iter().enumerate() {
                    if b.alive && b.dominance != 0 {
                        w.u32(i as u32);
                        w.u8(b.dominance.cast_unsigned());
                    }
                }
            });
        }
        if let Some(planar) = def.planar {
            write_section(w, TAG_PLANAR, |w| {
                w.f32(planar.slab);
            });
        }
        if has_articulations {
            write_section(w, TAG_ARTICULATIONS, |w| articulations.save(w));
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let _span = tracing::trace_span!("world_snapshot.load").entered();
        let version = r.u32()?;
        check_version(version)?;
        let section_count = r.u32()? as usize;
        check_section_count(section_count)?;
        let optional = optional_tags(r, section_count)?;
        check_optional_for_version(version, &optional)?;

        let mut def = read_section(r, TAG_WORLD_DEF, load_world_def)?;
        let (step_count, split_island_id) = read_section(r, TAG_STEP, |r| Ok((r.u64()?, r.i32()?)))?;
        if step_count == u64::MAX {
            return Err(DetStateError::bad_value("step count exceeds snapshot ceiling"));
        }
        let mut bodies = read_section(r, TAG_BODIES, |r| r.seq(Body::load))?;
        let (contacts, contact_ids) = read_section(r, TAG_CONTACTS, |r| {
            let contacts = r.seq(Contact::load)?;
            let contact_ids = IdPool::load(r)?;
            Ok((contacts, contact_ids))
        })?;
        let pairs = read_section(r, TAG_PAIRS, |r| {
            let count = r.length()?;
            let mut set = crate::world::PairKeySet::with_capacity(count);
            let mut prev: Option<PairKey> = None;
            for _ in 0..count {
                let key: PairKey = (r.i32()?, r.i32()?, r.i32()?, r.i32()?);
                if prev.is_some_and(|p| key <= p) {
                    return Err(DetStateError::bad_value("pair keys not strictly ascending"));
                }
                prev = Some(key);
                set.insert(key);
            }
            Ok(set)
        })?;
        let (mut islands, island_ids) = read_section(r, TAG_ISLANDS, |r| {
            let islands = r.seq(Island::load)?;
            let island_ids = IdPool::load(r)?;
            Ok((islands, island_ids))
        })?;
        let (mut sets, set_ids) = read_section(r, TAG_SOLVER_SETS, |r| {
            let sets = r.seq(SolverSet::load)?;
            let set_ids = IdPool::load(r)?;
            Ok((sets, set_ids))
        })?;
        let graph = read_section(r, TAG_GRAPH, ConstraintGraph::load)?;
        let (pending_displacement_edits, last_dirty_cells) = if optional.contains(&TAG_DISPLACEMENT) {
            let lists = read_section(r, TAG_DISPLACEMENT, load_displacement)?;
            if lists.0.is_empty() && lists.1.is_empty() {
                return Err(DetStateError::bad_value("empty displacement section"));
            }
            lists
        } else {
            (Vec::new(), Vec::new())
        };
        let (ccd_sensor_hits, ccd_hit_events) = if optional.contains(&TAG_CCD) {
            let (sensor_hits, hit_events) = read_section(r, TAG_CCD, |r| {
                for b in &mut bodies {
                    b.load_ccd_state(r)?;
                }
                Ok((
                    r.seq(ContinuousSensorHit::load)?,
                    r.seq(ContinuousHitEvent::load)?,
                ))
            })?;
            if !has_ccd_state(&bodies, &sensor_hits, &hit_events) {
                return Err(DetStateError::bad_value(
                    "continuous-collision section holds only defaults",
                ));
            }
            (sensor_hits, hit_events)
        } else {
            (Vec::new(), Vec::new())
        };
        let (joints, joint_islands) = if optional.contains(&TAG_JOINTS) {
            let (joints, joint_islands) = read_section(r, TAG_JOINTS, |r| {
                for b in &mut bodies {
                    b.collision_group = r.i32()?;
                }
                let joints = JointSet::load(r)?;
                let joint_islands = r.seq(|r| Ok((r.i32()?, r.i32()?)))?;
                for island in &mut islands {
                    island.joints = r.seq(load_joint_link)?;
                }
                for set in &mut sets {
                    set.joints = r.seq(|r| r.i32())?;
                }
                Ok((joints, joint_islands))
            })?;
            if !has_joint_state(&bodies, &joints) {
                return Err(DetStateError::bad_value("joint section holds only defaults"));
            }
            (joints, joint_islands)
        } else {
            (JointSet::default(), Vec::new())
        };
        let schedule = if optional.contains(&TAG_SCHEDULE) {
            let schedule = read_section(r, TAG_SCHEDULE, ScheduleState::load)?;
            if schedule.is_default() {
                return Err(DetStateError::bad_value("schedule section holds only defaults"));
            }
            schedule
        } else {
            ScheduleState::default()
        };
        let no_collide_pairs = no_collide_pairs_of(&joints);
        let (body_ids, mut events) = if optional.contains(&TAG_EVENTS) {
            let (threshold, body_ids, events) = read_section(r, TAG_EVENTS, |r| {
                let threshold = r.f32()?;
                let body_ids = IdPool::load(r)?;
                for b in &mut bodies {
                    b.load_event_state(r)?;
                }
                Ok((threshold, body_ids, EventBuffers::load_pending(r)?))
            })?;
            if !scalar_ok(threshold) || threshold < 0.0 {
                return Err(DetStateError::bad_value(
                    "hit event threshold is non-finite or negative",
                ));
            }
            def.hit_event_threshold = threshold;
            validate_body_ids(&body_ids, &bodies)?;
            if !has_event_state(&def, &body_ids, &bodies, &events) {
                return Err(DetStateError::bad_value("event section holds only defaults"));
            }
            (body_ids, events)
        } else {
            let body_ids = IdPool {
                free: Vec::new(),
                next: bodies.len() as i32,
            };
            (body_ids, EventBuffers::default())
        };
        let sensors = if optional.contains(&TAG_SENSORS) {
            let sensors = read_section(r, TAG_SENSORS, |r| r.seq(<Sensor as DetState>::load))?;
            if !has_sensor_state(&bodies, &sensors) {
                return Err(DetStateError::bad_value("sensor section holds only defaults"));
            }
            sensors
        } else {
            default_sensors(&bodies)
        };
        link_sensors(&mut bodies, &sensors)?;
        let contact_recycle_distance = if optional.contains(&TAG_WORLD_COMPLETE) {
            let distance = read_section(r, TAG_WORLD_COMPLETE, |r| {
                let distance = r.f32()?;
                if !distance.is_finite() || !(0.0..=MAX_SAFE_SCALAR).contains(&distance) {
                    return Err(DetStateError::bad_value(format_args!(
                        "contact recycle distance {distance}"
                    )));
                }
                for b in &mut bodies {
                    b.load_complete_state(r)?;
                }
                Ok(distance)
            })?;
            if !has_complete_state(&bodies, distance) {
                return Err(DetStateError::bad_value(
                    "world-complete section holds only defaults",
                ));
            }
            distance
        } else {
            CONTACT_RECYCLE_DISTANCE
        };
        if optional.contains(&TAG_QUERY_GEOMETRY) {
            read_section(r, TAG_QUERY_GEOMETRY, |r| {
                for b in &mut bodies {
                    b.shape.load_query_state(r)?;
                }
                Ok(())
            })?;
            if !has_query_state(&bodies) {
                return Err(DetStateError::bad_value(
                    "query-geometry section holds only defaults",
                ));
            }
        }
        // Bodies without a sleep-and-mass entry take the mass source their live mass implies.
        for b in &mut bodies {
            let implied = b.implied_mass_source();
            b.set_mass_source(implied);
        }
        let pending_asleep = if optional.contains(&TAG_SLEEP_MASS) {
            let pending_asleep = read_section(r, TAG_SLEEP_MASS, |r| {
                load_sleep_mass(r, &mut bodies, &sets, &mut events)
            })?;
            if !has_sleep_mass_state(&bodies, &pending_asleep, &events) {
                return Err(DetStateError::bad_value(
                    "sleep and mass section holds only defaults",
                ));
            }
            pending_asleep
        } else {
            Vec::new()
        };
        if optional.contains(&TAG_DOMINANCE) {
            read_section(r, TAG_DOMINANCE, |r| load_dominance(r, &mut bodies))?;
            if !has_dominance_state(&bodies) {
                return Err(DetStateError::bad_value("dominance section holds only defaults"));
            }
        }
        if optional.contains(&TAG_PLANAR) {
            let planar = read_section(r, TAG_PLANAR, load_planar)?;
            if def.gravity.z != 0.0 {
                return Err(DetStateError::bad_value(
                    "planar world snapshot has non-zero gravity.z",
                ));
            }
            def.planar = Some(planar);
        }
        let articulations = if optional.contains(&TAG_ARTICULATIONS) {
            read_section(r, TAG_ARTICULATIONS, |r| {
                crate::articulation::ArticulationStore::load(r, &bodies, &joints)
            })?
        } else {
            crate::articulation::ArticulationStore::default()
        };

        // Recompute derived fast-body count in index order; broadphase and solve stats start fresh.
        let fast_bodies = bodies.iter().filter(|b| b.alive && b.is_fast).count();
        let step_scratch = crate::world::StepScratch::from_bodies(&bodies);
        let world = Self {
            def,
            bodies,
            contacts,
            contact_ids,
            pairs,
            islands,
            island_ids,
            sets,
            set_ids,
            graph,
            split_island_id,
            step_count,
            pending_displacement_edits,
            last_dirty_cells,
            last_stats: SolveStats::default(),
            last_used_wide_solver: false,
            last_wide_constraints: 0,
            last_ccd_stats: ContinuousStats::default(),
            fast_bodies,
            ccd_sensor_hits,
            ccd_hit_events,
            joints,
            joint_islands,
            no_collide_pairs,
            schedule,
            schedule_scratch: ScheduleScratch::default(),
            custom_filter: None,
            pre_solve: None,
            reverse_ccd_order: false,
            broad: crate::pairs::TreeBroadPhase::new(),
            exec: crate::world::ExecConfig::default(),
            stage_clock: None,
            stage_times: crate::world::StageTimes::default(),
            solver_scratch: crate::solver::wide::dispatch::SolverScratch::default(),
            step_scratch,
            body_ids,
            sensors,
            events,
            pending_asleep,
            articulations,
            hit_candidates: Vec::new(),
            sensor_candidates: Vec::new(),
            sensor_prefix_max_x: Vec::new(),
            sensor_changed: Vec::new(),
            collide_ids: Vec::new(),
            collide_flagged: Vec::new(),
            contact_recycle_distance,
            frame: crate::event::FrameEvents::default(),
            capture: crate::capture::CaptureSlot::default(),
        };
        validate_world_structure(&world)?;
        validate_displacement(&world)?;
        world.validate_schedule()?;
        // Verify pair set matches live contacts exactly.
        let mut expected_pairs = crate::world::PairKeySet::with_capacity(world.pairs.len());
        let mut live_count = 0usize;
        for c in &world.contacts {
            if c.alive {
                let key = pair_key(c.body_a(), c.child_a, c.body_b(), c.child_b);
                if !expected_pairs.insert(key) {
                    return Err(DetStateError::bad_value("duplicate live contact pair"));
                }
                if !world.pairs.contains(&key) {
                    return Err(DetStateError::bad_value(
                        "saved pair set differs from live contacts",
                    ));
                }
                live_count += 1;
            }
        }
        if world.pairs.len() != live_count {
            return Err(DetStateError::bad_value(
                "saved pair set differs from live contacts",
            ));
        }
        Ok(world)
    }
}

impl World {
    /// Change the local execution profile ([`Mode::Strict`] or [`Mode::Fast`]) without altering
    /// simulation state or [`StateHash`].
    pub fn set_mode(&mut self, mode: Mode) {
        self.def.mode = mode;
    }

    /// Save this world at its current [`World::step_count`] as a framed [`state::snapshot`].
    pub fn save_snapshot(&self) -> Result<Vec<u8>, DetStateError> {
        state::snapshot(self, self.step_count)
    }

    /// Restore a framed snapshot into `self` under [`DetReadLimits::DEFAULT`], preserving
    /// `self.def().mode`. On error `self` is unchanged.
    pub fn restore_snapshot(&mut self, bytes: &[u8]) -> Result<u64, DetStateError> {
        self.restore_snapshot_with(bytes, DetReadLimits::DEFAULT)
    }

    /// Restore a framed snapshot into `self` under `limits`, preserving `self.def().mode`, the
    /// installed custom-filter and pre-solve callbacks, and the [`crate::ExecConfig`]. On error
    /// `self` is unchanged.
    pub fn restore_snapshot_with(
        &mut self,
        bytes: &[u8],
        limits: DetReadLimits,
    ) -> Result<u64, DetStateError> {
        let mode = self.def.mode;
        let (tick, mut loaded): (u64, World) = state::restore_with(bytes, limits)?;
        loaded.def.mode = mode;
        // Callbacks are local configuration, not snapshot state: keep the ones installed here.
        loaded.custom_filter = self.custom_filter.take();
        loaded.pre_solve = self.pre_solve.take();
        loaded.reverse_ccd_order = self.reverse_ccd_order;
        loaded.exec = self.exec;
        loaded.stage_clock = self.stage_clock;
        // The frame list is local output: keep the setting and the allocation, drop the events of
        // the replaced timeline.
        loaded.frame = std::mem::take(&mut self.frame);
        loaded.frame.clear();
        *self = loaded;
        Ok(tick)
    }

    /// Restore a framed snapshot into a fresh world running in `mode` (for example, restoring a
    /// [`Mode::Strict`] snapshot into a [`Mode::Fast`] world). The world starts with the default
    /// [`crate::ExecConfig`].
    pub fn restore_with_mode(bytes: &[u8], mode: Mode) -> Result<(u64, Self), DetStateError> {
        let (tick, mut loaded): (u64, World) = state::restore(bytes)?;
        loaded.def.mode = mode;
        Ok((tick, loaded))
    }
}

/// Rewrite a framed [`World`] snapshot at the same tick (ADR-14728). A current-version
/// envelope passes through after its length, tag and checksum are verified. A frame below
/// [`MIN_WORLD_SNAPSHOT_VERSION`] returns [`DetStateError::BadVersion`]. In particular, version 4
/// lacks the per-feature support impulses required to continue the recorded trajectory.
pub fn upgrade_world_snapshot(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
    let _span = tracing::trace_span!("world_snapshot.upgrade", len = bytes.len()).entered();
    let (tick, version, mut body) = state::open_frame_upto(
        bytes,
        DetReadLimits::DEFAULT,
        state::SnapshotKind::State,
        <World as DetState>::STATE_TAG,
        WORLD_SNAPSHOT_VERSION,
    )?;
    if version == WORLD_SNAPSHOT_VERSION {
        return Ok(bytes.to_vec());
    }
    if version < MIN_WORLD_SNAPSHOT_VERSION {
        return Err(DetStateError::BadVersion {
            found: version,
            expected: WORLD_SNAPSHOT_VERSION,
        });
    }
    let world = World::load(&mut body)?;
    body.finish()?;
    state::snapshot(&world, tick)
}

// -------------------------------------------------------------------------------------------------
// Validating state recorder (inspired by Jolt's StateRecorder)
// -------------------------------------------------------------------------------------------------

/// Where a validating replay diverged from a previously recorded [`WorldRecorder`] stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationMismatch {
    /// Entry index in the recorder stream.
    pub entry_index: usize,
    /// Step count of the expected world.
    pub expected_tick: u64,
    /// Step count of the actual world.
    pub found_tick: u64,
    /// Section tag containing the first differing byte, or `None` if in the body header.
    pub section: Option<[u8; 4]>,
    /// Byte offset inside the unframed body (or relative to section payload when `section` is `Some`).
    pub offset: usize,
    /// Expected byte value (or `None` when one buffer ended first).
    pub expected_byte: Option<u8>,
    /// Actual byte value (or `None` when one buffer ended first).
    pub found_byte: Option<u8>,
    /// Total length of the expected unframed body.
    pub expected_len: usize,
    /// Total length of the actual unframed body.
    pub found_len: usize,
}

impl fmt::Display for ValidationMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.section {
            Some(tag) => write!(
                f,
                "validation mismatch at entry {} (tick {} vs {}), section {:?} +{} bytes (expected {:?}, found {:?}; lengths {} vs {})",
                self.entry_index,
                self.expected_tick,
                self.found_tick,
                std::str::from_utf8(&tag).unwrap_or("????"),
                self.offset,
                self.expected_byte,
                self.found_byte,
                self.expected_len,
                self.found_len
            ),
            None => write!(
                f,
                "validation mismatch at entry {} (tick {} vs {}), header +{} bytes (expected {:?}, found {:?}; lengths {} vs {})",
                self.entry_index,
                self.expected_tick,
                self.found_tick,
                self.offset,
                self.expected_byte,
                self.found_byte,
                self.expected_len,
                self.found_len
            ),
        }
    }
}

impl std::error::Error for ValidationMismatch {}

/// Records a sequence of [`World`] snapshots and validates a re-stepped run byte for byte against
/// the recording, reporting the exact section and byte offset of any divergence (ADR-14304).
#[derive(Clone, Debug, Default)]
pub struct WorldRecorder {
    validating: bool,
    entries: Vec<(u64, Vec<u8>)>,
    cursor: usize,
}

impl WorldRecorder {
    /// A new recorder in recording mode.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the recorder is currently validating against recorded entries.
    pub const fn is_validating(&self) -> bool {
        self.validating
    }

    /// Switch between recording mode (`false`) and validating mode (`true`). Entering validating
    /// mode rewinds the validation cursor to entry 0.
    pub fn set_validating(&mut self, validating: bool) {
        self.validating = validating;
        if validating {
            self.cursor = 0;
        }
    }

    /// Number of recorded snapshots.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no snapshots have been recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Record `world` (when not validating) or compare `world`'s serialized bytes against the next
    /// recorded entry (when validating).
    pub fn capture(&mut self, world: &World) -> Result<(), DetStateError> {
        let body = state::to_bytes(world)?;
        if !self.validating {
            self.entries.push((world.step_count(), body));
            return Ok(());
        }
        self.validate_next(world.step_count(), &body)
            .map_err(DetStateError::bad_value)
    }

    /// Validate `world` against the next recorded entry and return a structured
    /// [`ValidationMismatch`] on divergence.
    pub fn validate_world(&mut self, world: &World) -> Result<(), ValidationMismatch> {
        let body = state::to_bytes(world).unwrap_or_default();
        self.validate_next(world.step_count(), &body)
    }

    fn validate_next(&mut self, found_tick: u64, found: &[u8]) -> Result<(), ValidationMismatch> {
        let entry_index = self.cursor;
        let Some((expected_tick, expected)) = self.entries.get(entry_index) else {
            return Err(ValidationMismatch {
                entry_index,
                expected_tick: 0,
                found_tick,
                section: None,
                offset: 0,
                expected_byte: None,
                found_byte: found.first().copied(),
                expected_len: 0,
                found_len: found.len(),
            });
        };
        self.cursor += 1;
        if expected.as_slice() == found && *expected_tick == found_tick {
            return Ok(());
        }
        let first_diff = expected
            .iter()
            .zip(found.iter())
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| expected.len().min(found.len()));
        let (section, offset) = locate_diff_section(expected, first_diff);
        Err(ValidationMismatch {
            entry_index,
            expected_tick: *expected_tick,
            found_tick,
            section,
            offset,
            expected_byte: expected.get(first_diff).copied(),
            found_byte: found.get(first_diff).copied(),
            expected_len: expected.len(),
            found_len: found.len(),
        })
    }
}

fn locate_diff_section(body: &[u8], byte_offset: usize) -> (Option<[u8; 4]>, usize) {
    if let Ok((_, sections)) = parse_sections(body) {
        for sec in sections {
            if byte_offset >= sec.header_offset && byte_offset < sec.payload_end() {
                let rel = byte_offset.saturating_sub(sec.payload_offset);
                return (Some(sec.tag), rel);
            }
        }
    }
    (None, byte_offset)
}

// -------------------------------------------------------------------------------------------------
// Ordered command log and capture format
// -------------------------------------------------------------------------------------------------

/// A mutating [`World`] API call recorded for deterministic replay and bug reports (ADR-14304).
#[derive(Clone, Debug, PartialEq)]
pub enum WorldCommand {
    /// [`World::create_body`].
    CreateBody(Box<BodyDef>),
    /// [`World::wake_body`].
    WakeBody(BodyId),
    /// [`World::set_linear_velocity`].
    SetLinearVelocity {
        /// Target body.
        id: BodyId,
        /// Linear velocity (m/s).
        velocity: Vec3,
    },
    /// [`World::set_angular_velocity`].
    SetAngularVelocity {
        /// Target body.
        id: BodyId,
        /// Angular velocity (rad/s).
        velocity: Vec3,
    },
    /// [`World::set_target_transform`].
    SetTargetTransform {
        /// Target body.
        id: BodyId,
        /// Target world transform.
        target: Transform,
        /// Step duration (s).
        dt: f32,
        /// Whether to wake a sleeping body if motion exceeds its sleep threshold.
        wake: bool,
    },
    /// [`World::step`].
    Step {
        /// Step duration (s).
        dt: f32,
    },
    /// [`World::set_motion_locks`].
    SetMotionLocks {
        /// Target body.
        id: BodyId,
        /// Per-axis locks.
        locks: MotionLocks,
    },
    /// [`World::set_user_data`].
    SetUserData {
        /// Target body.
        id: BodyId,
        /// Host value.
        user_data: u64,
    },
    /// [`World::set_contact_recycle_distance`].
    SetContactRecycleDistance {
        /// Recycling distance (m).
        distance: f32,
    },
}

/// One ordered entry in a [`WorldCommandLog`].
#[derive(Clone, Debug, PartialEq)]
pub struct CommandEntry {
    /// [`World::step_count`] when the command was issued.
    pub tick: u64,
    /// Monotonic sequence number within the log.
    pub seq: u32,
    /// The mutating operation.
    pub command: WorldCommand,
}

fn save_body_def(def: &BodyDef, w: &mut DetWriter) {
    let BodyDef {
        // Recorded by command tag 12 and its hash marker.
        start_asleep: _,
        body_type,
        position,
        rotation,
        linear_velocity,
        angular_velocity,
        linear_damping,
        angular_damping,
        gravity_scale,
        sleep_threshold,
        enable_sleep,
        allow_fast_rotation,
        continuous,
        // Written by `save_body_def_ext` (command tag 6) only when they differ from the defaults.
        is_bullet: _,
        safety_factor: _,
        // Written by `save_body_def_events` (command tag 7) only when they differ from the defaults.
        user_data: _,
        shape:
            crate::body::ShapeDef {
                geometry,
                density,
                material,
                filter: _,
                is_sensor: _,
                enable_sensor_events: _,
                enable_pre_solve_events: _,
                enable_custom_filtering: _,
                enable_contact_events: _,
                enable_hit_events: _,
                user_data: _,
                // Written by `save_body_def_query` (command tag 7) only for query-only shapes or
                // shapes with query geometry.
                role: _,
                query_geometry: _,
            },
    } = def;
    w.u32(Body::type_tag_of(*body_type));
    position.save(w);
    rotation.save(w);
    linear_velocity.save(w);
    angular_velocity.save(w);
    w.f32(*linear_damping);
    w.f32(*angular_damping);
    w.f32(*gravity_scale);
    w.f32(*sleep_threshold);
    w.bool(*enable_sleep);
    w.bool(*allow_fast_rotation);
    w.bool(*continuous);
    geometry.save(w);
    w.f32(*density);
    material.save(w);
}

fn load_body_def(r: &mut DetReader<'_>) -> Result<BodyDef, DetStateError> {
    let body_type = match r.u32()? {
        0 => BodyType::Static,
        1 => BodyType::Dynamic,
        2 => BodyType::Kinematic,
        k => return Err(DetStateError::bad_value(format_args!("body type {k}"))),
    };
    let position = Vec3::load(r)?;
    let rotation = Quaternion::load(r)?;
    let linear_velocity = Vec3::load(r)?;
    let angular_velocity = Vec3::load(r)?;
    let linear_damping = r.f32()?;
    let angular_damping = r.f32()?;
    let gravity_scale = r.f32()?;
    let sleep_threshold = r.f32()?;
    let enable_sleep = r.bool()?;
    let allow_fast_rotation = r.bool()?;
    let continuous = r.bool()?;
    let geometry = Shape::load(r)?;
    let density = r.f32()?;
    let material = Material::load(r)?;
    Ok(BodyDef {
        start_asleep: false,
        body_type,
        position,
        rotation,
        linear_velocity,
        angular_velocity,
        linear_damping,
        angular_damping,
        gravity_scale,
        sleep_threshold,
        enable_sleep,
        allow_fast_rotation,
        continuous,
        is_bullet: false,
        safety_factor: DEFAULT_SAFETY_FACTOR,
        user_data: 0,
        shape: crate::body::ShapeDef {
            geometry,
            density,
            material,
            filter: Filter::DEFAULT,
            is_sensor: false,
            enable_sensor_events: false,
            enable_pre_solve_events: false,
            enable_custom_filtering: false,
            enable_contact_events: false,
            enable_hit_events: false,
            user_data: None,
            role: crate::body::ShapeRole::Solid,
            query_geometry: None,
        },
    })
}

/// True when a [`BodyDef`] sets any continuous-collision, filter or sensor field away from its default.
///
/// Such a definition is recorded with command tag 6 so a default definition keeps the tag-0 bytes and hash.
fn body_def_has_ext(def: &BodyDef) -> bool {
    def.is_bullet
        || def.safety_factor.to_bits() != DEFAULT_SAFETY_FACTOR.to_bits()
        || def.shape.effective_role() == ShapeRole::Sensor
        || def.shape.enable_sensor_events
        || def.shape.enable_pre_solve_events
        || def.shape.enable_custom_filtering
        || def.shape.filter != Filter::DEFAULT
}

/// Write the continuous-collision, filter and sensor fields of `def`, in [`Body::save_ccd_state`] order.
fn save_body_def_ext(def: &BodyDef, w: &mut DetWriter) {
    w.bool(def.is_bullet);
    w.f32(def.safety_factor);
    w.bool(def.shape.effective_role() == ShapeRole::Sensor);
    w.bool(def.shape.enable_sensor_events);
    w.bool(def.shape.enable_pre_solve_events);
    w.bool(def.shape.enable_custom_filtering);
    def.shape.filter.save(w);
}

/// Read the fields written by [`save_body_def_ext`] into `def`.
fn load_body_def_ext(def: &mut BodyDef, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
    def.is_bullet = r.bool()?;
    let safety_factor = r.f32()?;
    if !(safety_factor.is_finite() && safety_factor >= 0.0) {
        return Err(DetStateError::bad_value("body def safety factor"));
    }
    def.safety_factor = safety_factor;
    def.shape.is_sensor = r.bool()?;
    def.shape.enable_sensor_events = r.bool()?;
    def.shape.enable_pre_solve_events = r.bool()?;
    def.shape.enable_custom_filtering = r.bool()?;
    def.shape.filter = Filter::load(r)?;
    Ok(())
}

/// True when a [`BodyDef`] sets any event or user-data field away from its default.
///
/// Such a definition is recorded with command tag 7 so older definitions keep their tag-0 or tag-6
/// bytes and hash.
fn body_def_has_events(def: &BodyDef) -> bool {
    def.user_data != 0
        || def.shape.enable_contact_events
        || def.shape.enable_hit_events
        || def.shape.user_data.is_some()
}

/// Write the event and user-data fields of `def`.
fn save_body_def_events(def: &BodyDef, w: &mut DetWriter) {
    w.u64(def.user_data);
    w.bool(def.shape.enable_contact_events);
    w.bool(def.shape.enable_hit_events);
    w.bool(def.shape.user_data.is_some());
    w.u64(def.shape.user_data.unwrap_or(0));
}

/// Read the fields written by [`save_body_def_events`] into `def`.
fn load_body_def_events(def: &mut BodyDef, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
    read_body_def_events(def, r)?;
    if !body_def_has_events(def) {
        return Err(DetStateError::bad_value(
            "body def event fields hold only defaults",
        ));
    }
    Ok(())
}

/// Read the fields written by [`save_body_def_events`] without requiring a non-default value:
/// command tag 11 always carries them ahead of the query fields, so they may all be defaults.
fn read_body_def_events(def: &mut BodyDef, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
    def.user_data = r.u64()?;
    def.shape.enable_contact_events = r.bool()?;
    def.shape.enable_hit_events = r.bool()?;
    let has_shape_data = r.bool()?;
    let shape_data = r.u64()?;
    if !has_shape_data && shape_data != 0 {
        return Err(DetStateError::bad_value(
            "body def shape user data without its flag",
        ));
    }
    def.shape.user_data = has_shape_data.then_some(shape_data);
    Ok(())
}

/// Mix the fields written by [`save_body_def_events`] behind a marker word, so a definition
/// without them keeps its earlier hash.
fn hash_body_def_events(def: &BodyDef, mix: &mut Mix) {
    mix.u64(0x4556_4E54_4445_4600);
    mix.u64(def.user_data);
    mix.u64(u64::from(def.shape.enable_contact_events));
    mix.u64(u64::from(def.shape.enable_hit_events));
    mix.u64(u64::from(def.shape.user_data.is_some()));
    mix.u64(def.shape.user_data.unwrap_or(0));
}

/// Mix the fields written by [`save_body_def_ext`].
fn hash_body_def_ext(def: &BodyDef, mix: &mut Mix) {
    mix.u64(u64::from(def.is_bullet));
    mix.f32(def.safety_factor);
    mix.u64(u64::from(def.shape.effective_role() == ShapeRole::Sensor));
    mix.u64(u64::from(def.shape.enable_sensor_events));
    mix.u64(u64::from(def.shape.enable_pre_solve_events));
    mix.u64(u64::from(def.shape.enable_custom_filtering));
    def.shape.filter.hash_into(mix);
}

/// True when a [`BodyDef`] is query-only or carries query geometry.
///
/// Such a definition is recorded with command tag 7 so every other definition keeps its tag-0 or
/// tag-6 bytes and hash.
fn body_def_has_query(def: &BodyDef) -> bool {
    def.shape.role == ShapeRole::QueryOnly || def.shape.query_geometry.is_some()
}

/// Write the query-only flag and optional query geometry of `def`.
fn save_body_def_query(def: &BodyDef, w: &mut DetWriter) {
    w.bool(def.shape.role == ShapeRole::QueryOnly);
    match &def.shape.query_geometry {
        Some(shape) => {
            w.bool(true);
            shape.save(w);
        }
        None => w.bool(false),
    }
}

/// Read the fields written by [`save_body_def_query`] into `def`.
fn load_body_def_query(def: &mut BodyDef, r: &mut DetReader<'_>) -> Result<(), DetStateError> {
    if r.bool()? {
        if def.shape.is_sensor {
            return Err(DetStateError::bad_value(
                "body def is both a sensor and query-only",
            ));
        }
        def.shape.role = ShapeRole::QueryOnly;
    }
    def.shape.query_geometry = if r.bool()? { Some(Shape::load(r)?) } else { None };
    if !body_def_has_query(def) {
        return Err(DetStateError::bad_value("query body def holds only defaults"));
    }
    Ok(())
}

/// Mix the fields written by [`save_body_def_query`].
fn hash_body_def_query(def: &BodyDef, mix: &mut Mix) {
    mix.u64(0x5147_4445_4651);
    mix.u64(u64::from(def.shape.role == ShapeRole::QueryOnly));
    match &def.shape.query_geometry {
        Some(shape) => {
            mix.u64(1);
            shape.hash_into(mix);
        }
        None => mix.u64(0),
    }
}

fn hash_body_def(def: &BodyDef, mix: &mut Mix) {
    let BodyDef {
        // Recorded by command tag 12 and its hash marker.
        start_asleep: _,
        body_type,
        position,
        rotation,
        linear_velocity,
        angular_velocity,
        linear_damping,
        angular_damping,
        gravity_scale,
        sleep_threshold,
        enable_sleep,
        allow_fast_rotation,
        continuous,
        // Written by `save_body_def_ext` (command tag 6) only when they differ from the defaults.
        is_bullet: _,
        safety_factor: _,
        // Written by `save_body_def_events` (command tag 7) only when they differ from the defaults.
        user_data: _,
        shape:
            crate::body::ShapeDef {
                geometry,
                density,
                material,
                filter: _,
                is_sensor: _,
                enable_sensor_events: _,
                enable_pre_solve_events: _,
                enable_custom_filtering: _,
                enable_contact_events: _,
                enable_hit_events: _,
                user_data: _,
                // Written by `save_body_def_query` (command tag 11) only for query-only shapes or
                // shapes with query geometry.
                role: _,
                query_geometry: _,
            },
    } = def;
    mix.u64(u64::from(Body::type_tag_of(*body_type)));
    position.hash_into(mix);
    rotation.hash_into(mix);
    linear_velocity.hash_into(mix);
    angular_velocity.hash_into(mix);
    mix.f32(*linear_damping);
    mix.f32(*angular_damping);
    mix.f32(*gravity_scale);
    mix.f32(*sleep_threshold);
    mix.u64(u64::from(*enable_sleep));
    mix.u64(u64::from(*allow_fast_rotation));
    mix.u64(u64::from(*continuous));
    geometry.hash_into(mix);
    mix.f32(*density);
    material.hash_into(mix);
}

impl WorldCommand {
    /// Apply this command to `world`. Out-of-range body ids return `DetStateError::BadValue`.
    pub fn apply(&self, world: &mut World) -> Result<Option<BodyId>, DetStateError> {
        match self {
            WorldCommand::CreateBody(def) => {
                let id = world.create_body(def).map_err(DetStateError::bad_value)?;
                Ok(Some(id))
            }
            WorldCommand::WakeBody(id) => {
                check_body_id(world, *id)?;
                world.wake_body(*id);
                Ok(None)
            }
            WorldCommand::SetLinearVelocity { id, velocity } => {
                check_body_id(world, *id)?;
                world.set_linear_velocity(*id, *velocity);
                Ok(None)
            }
            WorldCommand::SetAngularVelocity { id, velocity } => {
                check_body_id(world, *id)?;
                world.set_angular_velocity(*id, *velocity);
                Ok(None)
            }
            WorldCommand::SetTargetTransform { id, target, dt, wake } => {
                check_body_id(world, *id)?;
                world.set_target_transform(*id, *target, *dt, *wake);
                Ok(None)
            }
            WorldCommand::Step { dt } => {
                if !dt.is_finite() || *dt < 0.0 {
                    return Err(DetStateError::bad_value(format_args!("invalid step dt {dt}")));
                }
                world.step(*dt);
                Ok(None)
            }
            WorldCommand::SetMotionLocks { id, locks } => {
                check_body_id(world, *id)?;
                world.set_motion_locks(*id, *locks);
                Ok(None)
            }
            WorldCommand::SetUserData { id, user_data } => {
                check_body_id(world, *id)?;
                world.set_user_data(*id, *user_data);
                Ok(None)
            }
            WorldCommand::SetContactRecycleDistance { distance } => {
                world.set_contact_recycle_distance(*distance);
                Ok(None)
            }
        }
    }

    fn save(&self, w: &mut DetWriter) {
        match self {
            WorldCommand::CreateBody(def) if def.start_asleep => {
                // Tag 12 wraps the tag-0, 6, 7 or 11 record of the same definition and marks it
                // start asleep, so definitions without the flag keep their bytes.
                w.u8(12);
                let awake = BodyDef {
                    start_asleep: false,
                    ..(**def).clone()
                };
                WorldCommand::CreateBody(Box::new(awake)).save(w);
            }
            WorldCommand::CreateBody(def) => {
                // Tag 6 carries the continuous-collision, filter and sensor fields after the tag-0
                // payload; tag 7 adds the event and user-data fields after the tag-6 payload; tag 11 adds the
                // query-only flag and query geometry after the tag-7 payload.
                if body_def_has_query(def) {
                    w.u8(11);
                    save_body_def(def, w);
                    save_body_def_ext(def, w);
                    save_body_def_events(def, w);
                    save_body_def_query(def, w);
                } else if body_def_has_events(def) {
                    w.u8(7);
                    save_body_def(def, w);
                    save_body_def_ext(def, w);
                    save_body_def_events(def, w);
                } else if body_def_has_ext(def) {
                    w.u8(6);
                    save_body_def(def, w);
                    save_body_def_ext(def, w);
                } else {
                    w.u8(0);
                    save_body_def(def, w);
                }
            }
            WorldCommand::WakeBody(id) => {
                w.u8(1);
                w.i32(id.raw());
            }
            WorldCommand::SetLinearVelocity { id, velocity } => {
                w.u8(2);
                w.i32(id.raw());
                velocity.save(w);
            }
            WorldCommand::SetAngularVelocity { id, velocity } => {
                w.u8(3);
                w.i32(id.raw());
                velocity.save(w);
            }
            WorldCommand::SetTargetTransform {
                id,
                target: Transform { p, q },
                dt,
                wake,
            } => {
                w.u8(4);
                w.i32(id.raw());
                p.save(w);
                q.save(w);
                w.f32(*dt);
                w.bool(*wake);
            }
            WorldCommand::Step { dt } => {
                w.u8(5);
                w.f32(*dt);
            }
            WorldCommand::SetMotionLocks { id, locks } => {
                w.u8(8);
                w.i32(id.raw());
                w.u8(locks.to_bits());
            }
            WorldCommand::SetUserData { id, user_data } => {
                w.u8(9);
                w.i32(id.raw());
                w.u64(*user_data);
            }
            WorldCommand::SetContactRecycleDistance { distance } => {
                w.u8(10);
                w.f32(*distance);
            }
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(WorldCommand::CreateBody(Box::new(load_body_def(r)?))),
            1 => Ok(WorldCommand::WakeBody(BodyId::from_raw(r.i32()?))),
            2 => Ok(WorldCommand::SetLinearVelocity {
                id: BodyId::from_raw(r.i32()?),
                velocity: Vec3::load(r)?,
            }),
            3 => Ok(WorldCommand::SetAngularVelocity {
                id: BodyId::from_raw(r.i32()?),
                velocity: Vec3::load(r)?,
            }),
            4 => Ok(WorldCommand::SetTargetTransform {
                id: BodyId::from_raw(r.i32()?),
                target: Transform::new(Vec3::load(r)?, Quaternion::load(r)?),
                dt: r.f32()?,
                wake: r.bool()?,
            }),
            5 => Ok(WorldCommand::Step { dt: r.f32()? }),
            6 => {
                let mut def = load_body_def(r)?;
                load_body_def_ext(&mut def, r)?;
                Ok(WorldCommand::CreateBody(Box::new(def)))
            }
            7 => {
                let mut def = load_body_def(r)?;
                load_body_def_ext(&mut def, r)?;
                load_body_def_events(&mut def, r)?;
                Ok(WorldCommand::CreateBody(Box::new(def)))
            }
            8 => {
                let id = BodyId::from_raw(r.i32()?);
                let bits = r.u8()?;
                if bits & !0x3f != 0 {
                    return Err(DetStateError::bad_value(format_args!(
                        "motion lock bits {bits:#x}"
                    )));
                }
                Ok(WorldCommand::SetMotionLocks {
                    id,
                    locks: MotionLocks::from_bits(bits),
                })
            }
            9 => Ok(WorldCommand::SetUserData {
                id: BodyId::from_raw(r.i32()?),
                user_data: r.u64()?,
            }),
            10 => Ok(WorldCommand::SetContactRecycleDistance { distance: r.f32()? }),
            11 => {
                let mut def = load_body_def(r)?;
                load_body_def_ext(&mut def, r)?;
                read_body_def_events(&mut def, r)?;
                load_body_def_query(&mut def, r)?;
                Ok(WorldCommand::CreateBody(Box::new(def)))
            }
            12 => match WorldCommand::load(r)? {
                WorldCommand::CreateBody(mut def) if !def.start_asleep => {
                    def.start_asleep = true;
                    Ok(WorldCommand::CreateBody(def))
                }
                _ => Err(DetStateError::bad_value(
                    "start-asleep world command does not wrap a body definition",
                )),
            },
            tag => Err(DetStateError::bad_value(format_args!("world command tag {tag}"))),
        }
    }
}

impl StateHash for WorldCommand {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            WorldCommand::CreateBody(def) => {
                mix.u64(0);
                hash_body_def(def, mix);
                if body_def_has_ext(def) || body_def_has_query(def) {
                    hash_body_def_ext(def, mix);
                }
                if body_def_has_events(def) {
                    hash_body_def_events(def, mix);
                }
                if body_def_has_query(def) {
                    hash_body_def_query(def, mix);
                }
                if def.start_asleep {
                    mix.u64(0x534C_4D53_4153_4C50);
                }
            }
            WorldCommand::WakeBody(id) => {
                mix.u64(1);
                mix.u64(i64::from(id.raw()) as u64);
            }
            WorldCommand::SetLinearVelocity { id, velocity } => {
                mix.u64(2);
                mix.u64(i64::from(id.raw()) as u64);
                velocity.hash_into(mix);
            }
            WorldCommand::SetAngularVelocity { id, velocity } => {
                mix.u64(3);
                mix.u64(i64::from(id.raw()) as u64);
                velocity.hash_into(mix);
            }
            WorldCommand::SetTargetTransform { id, target, dt, wake } => {
                mix.u64(4);
                mix.u64(i64::from(id.raw()) as u64);
                target.hash_into(mix);
                mix.f32(*dt);
                mix.u64(u64::from(*wake));
            }
            WorldCommand::Step { dt } => {
                mix.u64(5);
                mix.f32(*dt);
            }
            WorldCommand::SetMotionLocks { id, locks } => {
                mix.u64(7);
                mix.u64(i64::from(id.raw()) as u64);
                mix.u64(u64::from(locks.to_bits()));
            }
            WorldCommand::SetUserData { id, user_data } => {
                mix.u64(8);
                mix.u64(i64::from(id.raw()) as u64);
                mix.u64(*user_data);
            }
            WorldCommand::SetContactRecycleDistance { distance } => {
                mix.u64(9);
                mix.f32(*distance);
            }
        }
    }
}

fn check_body_id(world: &World, id: BodyId) -> Result<(), DetStateError> {
    let raw = id.raw();
    if raw < 0 || raw as usize >= world.body_count() {
        return Err(DetStateError::bad_value(format_args!(
            "command body id {raw} out of range 0..{}",
            world.body_count()
        )));
    }
    Ok(())
}

/// Ordered log of mutating [`World`] calls, keyed by tick and sequence number.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorldCommandLog {
    entries: Vec<CommandEntry>,
    next_seq: u32,
}

impl WorldCommandLog {
    /// An empty command log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a command issued at `tick`.
    ///
    /// Returns an error without changing the log if ticks decrease or the `u32` sequence
    /// space is exhausted. Sequence `u32::MAX` is reserved as the exhausted next-sequence value.
    pub fn push(&mut self, tick: u64, command: WorldCommand) -> Result<(), DetStateError> {
        self.check_append(tick)?;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.entries.push(CommandEntry { tick, seq, command });
        Ok(())
    }

    fn check_append(&self, tick: u64) -> Result<(), DetStateError> {
        if self.next_seq == u32::MAX {
            return Err(DetStateError::bad_value("command sequence exhausted"));
        }
        if self.entries.last().is_some_and(|entry| tick < entry.tick) {
            return Err(DetStateError::bad_value("command tick decreases"));
        }
        Ok(())
    }

    /// Recorded entries in issue order.
    pub fn entries(&self) -> &[CommandEntry] {
        &self.entries
    }

    /// Number of recorded commands.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the log has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl StateHash for WorldCommandLog {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { entries, next_seq } = self;
        mix.u64(u64::from(*next_seq));
        mix.u64(entries.len() as u64);
        for CommandEntry { tick, seq, command } in entries {
            mix.u64(*tick);
            mix.u64(u64::from(*seq));
            command.hash_into(mix);
        }
    }
}

impl DetState for WorldCommandLog {
    const STATE_TAG: [u8; 8] = *b"phycmdlg";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let Self { entries, next_seq } = self;
        w.u32(*next_seq);
        w.seq(entries, |w, CommandEntry { tick, seq, command }| {
            w.u64(*tick);
            w.u32(*seq);
            command.save(w);
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let next_seq = r.u32()?;
        let entries = r.seq(|r| {
            let tick = r.u64()?;
            let seq = r.u32()?;
            let command = WorldCommand::load(r)?;
            Ok(CommandEntry { tick, seq, command })
        })?;
        // Verify ticks are non-decreasing and sequence numbers are strictly ascending.
        let mut prev: Option<(u64, u32)> = None;
        for entry in &entries {
            if let Some((pt, ps)) = prev
                && (entry.tick < pt || entry.seq <= ps)
            {
                return Err(DetStateError::bad_value("command log entries out of order"));
            }
            prev = Some((entry.tick, entry.seq));
        }
        if prev.map_or(next_seq != 0, |(_, seq)| next_seq <= seq) {
            return Err(DetStateError::bad_value("invalid command log next sequence"));
        }
        Ok(Self { entries, next_seq })
    }
}

/// One hash checkpoint recorded inside a [`WorldCapture`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureCheckpoint {
    /// Number of commands applied from [`WorldCapture::log`] when this checkpoint was recorded.
    pub command_index: u32,
    /// [`World::step_count`] at this checkpoint.
    pub tick: u64,
    /// Expected [`StateHash::state_hash`] of the [`World`].
    pub state_hash: u64,
}

/// Capture and bug-report bundle: an initial framed [`World`] snapshot, the ordered
/// [`WorldCommandLog`] issued from that snapshot, and optional [`CaptureCheckpoint`]s checked on
/// replay (ADR-14304).
#[derive(Clone, Debug, PartialEq)]
pub struct WorldCapture {
    /// Framed initial [`World`] snapshot written by [`World::save_snapshot`].
    pub initial_snapshot: Vec<u8>,
    /// Mutating commands issued after the initial snapshot.
    pub log: WorldCommandLog,
    /// Expected checkpoints checked after the matching number of commands during replay.
    pub checkpoints: Vec<CaptureCheckpoint>,
}

impl WorldCapture {
    /// Restore [`Self::initial_snapshot`] in `mode`, replay every entry in [`Self::log`] in order,
    /// verify every checkpoint in [`Self::checkpoints`], and return the final [`World`].
    pub fn replay(&self, mode: Mode) -> Result<World, DetStateError> {
        // An older capture's initial snapshot replays through the same upgrade a host would run.
        let initial = upgrade_world_snapshot(&self.initial_snapshot)?;
        let (start_tick, mut world) = World::restore_with_mode(&initial, mode)?;
        if start_tick != world.step_count() {
            return Err(DetStateError::bad_value(format_args!(
                "capture initial snapshot tick {start_tick} != world step_count {}",
                world.step_count()
            )));
        }
        let mut cp_cursor = 0usize;
        let check_at = |cmd_idx: usize, world: &World, cp_cursor: &mut usize| -> Result<(), DetStateError> {
            while let Some(cp) = self.checkpoints.get(*cp_cursor) {
                if cp.command_index as usize != cmd_idx {
                    break;
                }
                if cp.tick != world.step_count() {
                    return Err(DetStateError::bad_value(format_args!(
                        "checkpoint tick {} != world step_count {} at cmd {cmd_idx}",
                        cp.tick,
                        world.step_count()
                    )));
                }
                let actual = world.state_hash();
                if actual != cp.state_hash {
                    return Err(DetStateError::bad_value(format_args!(
                        "checkpoint mismatch at cmd {cmd_idx} tick {}: expected {:#018x}, got {actual:#018x}",
                        cp.tick, cp.state_hash
                    )));
                }
                *cp_cursor += 1;
            }
            Ok(())
        };
        check_at(0, &world, &mut cp_cursor)?;
        for (idx, entry) in self.log.entries().iter().enumerate() {
            if entry.tick != world.step_count() {
                return Err(DetStateError::bad_value(format_args!(
                    "command seq {} expects tick {}, world is at {}",
                    entry.seq,
                    entry.tick,
                    world.step_count()
                )));
            }
            entry.command.apply(&mut world)?;
            check_at(idx + 1, &world, &mut cp_cursor)?;
        }
        if cp_cursor != self.checkpoints.len() {
            return Err(DetStateError::bad_value(
                "capture ended before all checkpoints were reached",
            ));
        }
        Ok(world)
    }
}

impl DetState for WorldCapture {
    const STATE_TAG: [u8; 8] = *b"phycapt\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let Self {
            initial_snapshot,
            log,
            checkpoints,
        } = self;
        w.bytes(initial_snapshot);
        log.save(w);
        w.seq(
            checkpoints,
            |w,
             &CaptureCheckpoint {
                 command_index,
                 tick,
                 state_hash,
             }| {
                w.u32(command_index);
                w.u64(tick);
                w.u64(state_hash);
            },
        );
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let initial_snapshot = r.bytes()?.to_vec();
        let log = WorldCommandLog::load(r)?;
        let checkpoints = r.seq(|r| {
            Ok(CaptureCheckpoint {
                command_index: r.u32()?,
                tick: r.u64()?,
                state_hash: r.u64()?,
            })
        })?;
        Ok(Self {
            initial_snapshot,
            log,
            checkpoints,
        })
    }
}

/// Wraps a [`World`] and records every mutating call into a [`WorldCapture`].
#[derive(Clone, Debug)]
pub struct RecordedWorld {
    world: World,
    initial_snapshot: Vec<u8>,
    log: WorldCommandLog,
    checkpoints: Vec<CaptureCheckpoint>,
}

impl RecordedWorld {
    /// Start recording from `world`'s current state.
    pub fn start(world: World) -> Result<Self, DetStateError> {
        let initial_snapshot = world.save_snapshot()?;
        Ok(Self {
            world,
            initial_snapshot,
            log: WorldCommandLog::new(),
            checkpoints: Vec::new(),
        })
    }

    /// Borrow the underlying world for read-only inspection.
    pub fn world(&self) -> &World {
        &self.world
    }

    /// Record a hash checkpoint after the commands issued so far.
    pub fn checkpoint(&mut self) {
        self.checkpoints.push(CaptureCheckpoint {
            command_index: self.log.len() as u32,
            tick: self.world.step_count(),
            state_hash: self.world.state_hash(),
        });
    }

    /// Forward and record [`World::create_body`], refusing log exhaustion before creation.
    pub fn create_body(&mut self, def: &BodyDef) -> Result<BodyId, DetStateError> {
        self.log.check_append(self.world.step_count())?;
        let id = self
            .world
            .create_body(def)
            .map_err(|e| DetStateError::bad_value(e.to_string()))?;
        self.log.push(
            self.world.step_count(),
            WorldCommand::CreateBody(Box::new(def.clone())),
        )?;
        Ok(id)
    }

    /// Forward and record [`World::wake_body`], returning log exhaustion/order errors.
    pub fn wake_body(&mut self, id: BodyId) -> Result<(), DetStateError> {
        self.log
            .push(self.world.step_count(), WorldCommand::WakeBody(id))?;
        self.world.wake_body(id);
        Ok(())
    }

    /// Forward and record [`World::set_linear_velocity`], returning log exhaustion/order errors.
    pub fn set_linear_velocity(&mut self, id: BodyId, velocity: Vec3) -> Result<(), DetStateError> {
        self.log.push(
            self.world.step_count(),
            WorldCommand::SetLinearVelocity { id, velocity },
        )?;
        self.world.set_linear_velocity(id, velocity);
        Ok(())
    }

    /// Forward and record [`World::set_angular_velocity`], returning log exhaustion/order errors.
    pub fn set_angular_velocity(&mut self, id: BodyId, velocity: Vec3) -> Result<(), DetStateError> {
        self.log.push(
            self.world.step_count(),
            WorldCommand::SetAngularVelocity { id, velocity },
        )?;
        self.world.set_angular_velocity(id, velocity);
        Ok(())
    }

    /// Forward and record [`World::set_target_transform`], returning log exhaustion/order errors.
    pub fn set_target_transform(
        &mut self,
        id: BodyId,
        target: Transform,
        dt: f32,
        wake: bool,
    ) -> Result<(), DetStateError> {
        self.log.push(
            self.world.step_count(),
            WorldCommand::SetTargetTransform { id, target, dt, wake },
        )?;
        self.world.set_target_transform(id, target, dt, wake);
        Ok(())
    }

    /// Forward and record [`World::set_motion_locks`], returning log exhaustion/order errors.
    pub fn set_motion_locks(&mut self, id: BodyId, locks: MotionLocks) -> Result<(), DetStateError> {
        self.log.push(
            self.world.step_count(),
            WorldCommand::SetMotionLocks { id, locks },
        )?;
        self.world.set_motion_locks(id, locks);
        Ok(())
    }

    /// Forward and record [`World::set_user_data`], returning log exhaustion/order errors.
    pub fn set_user_data(&mut self, id: BodyId, user_data: u64) -> Result<(), DetStateError> {
        self.log.push(
            self.world.step_count(),
            WorldCommand::SetUserData { id, user_data },
        )?;
        self.world.set_user_data(id, user_data);
        Ok(())
    }

    /// Forward and record [`World::set_contact_recycle_distance`], returning log exhaustion/order
    /// errors.
    pub fn set_contact_recycle_distance(&mut self, distance: f32) -> Result<(), DetStateError> {
        self.log.push(
            self.world.step_count(),
            WorldCommand::SetContactRecycleDistance { distance },
        )?;
        self.world.set_contact_recycle_distance(distance);
        Ok(())
    }

    /// Forward and record [`World::step`], returning log exhaustion/order errors before stepping.
    pub fn step(&mut self, dt: f32) -> Result<(), DetStateError> {
        self.log
            .push(self.world.step_count(), WorldCommand::Step { dt })?;
        self.world.step(dt);
        Ok(())
    }

    /// Finish recording and return the [`WorldCapture`].
    pub fn into_capture(self) -> WorldCapture {
        WorldCapture {
            initial_snapshot: self.initial_snapshot,
            log: self.log,
            checkpoints: self.checkpoints,
        }
    }
}

#[cfg(test)]
mod link_tests;

#[cfg(test)]
mod recording_tests {
    use super::*;
    use crate::ShapeDef;

    #[test]
    fn exhausted_recording_refuses_mutation_atomically() {
        let mut rec = RecordedWorld::start(World::new(WorldDef::default())).expect("valid test fixture");
        let def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        );
        let id = rec.create_body(&def).expect("create recorded body");
        rec.step(0.0).expect("record first step");
        rec.log.entries.last_mut().expect("recorded step").seq = u32::MAX - 1;
        rec.log.next_seq = u32::MAX;
        let before = state::to_bytes(rec.world()).expect("valid test fixture");
        let log_before = state::to_bytes(&rec.log).expect("save exhausted log");
        state::from_bytes::<WorldCommandLog>(&log_before, DetReadLimits::DEFAULT)
            .expect("exhausted log remains loadable");
        assert!(rec.create_body(&def).is_err());
        assert!(rec.wake_body(id).is_err());
        assert!(rec.set_linear_velocity(id, Vec3::X).is_err());
        assert!(rec.set_angular_velocity(id, Vec3::Y).is_err());
        assert!(
            rec.set_target_transform(id, Transform::new(Vec3::ZERO, Quaternion::IDENTITY), 1.0, true)
                .is_err()
        );
        assert!(rec.step(0.0).is_err());
        assert_eq!(state::to_bytes(rec.world()).expect("valid test fixture"), before);
        assert_eq!(state::to_bytes(&rec.log).expect("save unchanged log"), log_before);
    }
}

#[cfg(test)]
mod mesh_cache_tests {
    use std::sync::Arc;

    use super::*;
    use crate::ShapeDef;
    use crate::geom::mesh::{Mesh, MeshData};
    use crate::narrow::manifold::SeparatingFeature;

    /// A box resting on a 4 x 4 m grid mesh, stepped until the pair holds a mesh contact cache.
    fn box_on_mesh() -> World {
        let mut world = World::new(WorldDef {
            enable_sleep: false,
            ..WorldDef::default()
        });
        let grid = MeshData::create_grid(4, 4, 1.0, 1, true).expect("valid test fixture");
        let ground = ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(grid))));
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground))
            .expect("valid test fixture");
        let cube = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        world
            .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(0.1, 0.52, 0.2), cube))
            .expect("valid test fixture");
        for _ in 0..10 {
            world.step(1.0 / 60.0);
        }
        world
    }

    /// Rewrites the first cached triangle's SAT axis, saves, and reports whether the restore
    /// accepted the snapshot.
    fn restores_with_sat(kind: SeparatingFeature, index_a: u8, index_b: u8) -> bool {
        let mut world = box_on_mesh();
        let entry = world
            .contacts
            .iter_mut()
            .find_map(|c| c.sim.mesh_cache.as_mut())
            .and_then(|mc| mc.triangle_cache.first_mut())
            .expect("box on mesh caches a triangle");
        entry.cache.sat.kind = kind as u8;
        entry.cache.sat.index_a = index_a;
        entry.cache.sat.index_b = index_b;
        let bytes = world.save_snapshot().expect("valid test fixture");
        let mut fresh = World::new(WorldDef::default());
        fresh.restore_snapshot(&bytes).is_ok()
    }

    #[test]
    fn mesh_cache_sat_indices_are_bounded_by_the_convex_hull() {
        let world = box_on_mesh();
        let bytes = world.save_snapshot().expect("valid test fixture");
        let mut fresh = World::new(WorldDef::default());
        fresh
            .restore_snapshot(&bytes)
            .expect("box-on-mesh snapshot restores");
        let edges = match world.bodies[1].shape.geometry.as_ref() {
            Shape::Hull(h) => h.edges.len(),
            _ => unreachable!("the dynamic body is a cuboid hull"),
        };
        let last_edge = u8::try_from(edges - 1).expect("cuboid edge count fits u8");
        assert!(restores_with_sat(SeparatingFeature::FaceAxisB, 0, 0));
        assert!(!restores_with_sat(SeparatingFeature::FaceAxisB, 0, u8::MAX));
        assert!(!restores_with_sat(SeparatingFeature::FaceAxisA, 1, 0));
        assert!(!restores_with_sat(SeparatingFeature::EdgePairAxis, 3, 0));
        assert!(!restores_with_sat(SeparatingFeature::EdgePairAxis, 0, last_edge));
    }

    /// Rewrites the first mesh cache's stored source pose, saves, and reports whether the restore
    /// accepted the snapshot.
    fn restores_with_query_pose(pose: Option<Transform>) -> bool {
        let mut world = box_on_mesh();
        let cache = world
            .contacts
            .iter_mut()
            .find_map(|c| c.sim.mesh_cache.as_mut())
            .expect("box on mesh holds a mesh cache");
        cache.query_pose = pose;
        let bytes = world.save_snapshot().expect("valid test fixture");
        let mut fresh = World::new(WorldDef::default());
        fresh.restore_snapshot(&bytes).is_ok()
    }

    #[test]
    fn mesh_cache_query_pose_round_trips_and_is_validated() {
        let world = box_on_mesh();
        let stored = world
            .contacts
            .iter()
            .find_map(|c| c.sim.mesh_cache.as_ref())
            .and_then(|mc| mc.query_pose)
            .expect("a stepped mesh contact records its source pose");
        let bytes = world.save_snapshot().expect("valid test fixture");
        let mut fresh = World::new(WorldDef::default());
        fresh
            .restore_snapshot(&bytes)
            .expect("box-on-mesh snapshot restores");
        let restored = fresh
            .contacts
            .iter()
            .find_map(|c| c.sim.mesh_cache.as_ref())
            .and_then(|mc| mc.query_pose)
            .expect("restored mesh cache keeps its source pose");
        assert_eq!(restored, stored);

        assert!(restores_with_query_pose(None));
        assert!(restores_with_query_pose(Some(stored)));
        let nan_p = Transform::new(Vec3::new(f32::NAN, 0.0, 0.0), stored.q);
        assert!(!restores_with_query_pose(Some(nan_p)));
        let scaled_q = Quaternion::new(Vec3::ZERO, 2.0);
        assert!(!restores_with_query_pose(Some(Transform::new(
            stored.p, scaled_q
        ))));
    }

    #[test]
    fn mesh_cache_query_pose_is_hashed() {
        let mut cache = MeshContactCache::default();
        let empty = cache.state_hash();
        cache.query_pose = Some(Transform::new(Vec3::ZERO, Quaternion::IDENTITY));
        let at_origin = cache.state_hash();
        cache.query_pose = Some(Transform::new(Vec3::X, Quaternion::IDENTITY));
        assert_ne!(empty, at_origin);
        assert_ne!(at_origin, cache.state_hash());
    }
}

#[cfg(test)]
mod contact_flag_tests {
    use super::*;
    use crate::ShapeDef;

    /// Two unit spheres `gap` meters apart, stepped once so that their contact exists.
    fn sphere_pair(gap: f32) -> World {
        let mut world = World::new(WorldDef {
            enable_sleep: false,
            gravity: Vec3::ZERO,
            ..WorldDef::default()
        });
        for x in [0.0, 1.0 + gap] {
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, 0.0, 0.0),
                    ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
                ))
                .expect("valid test fixture");
        }
        world.step(1.0 / 60.0);
        world
    }

    /// Flips `flags` on the pair's contact, saves, and reports whether the restore accepted the
    /// snapshot.
    fn restores_with_flipped(world: &World, flags: u32) -> bool {
        let bytes = world.save_snapshot().expect("valid test fixture");
        let mut edited = World::new(WorldDef::default());
        edited
            .restore_snapshot(&bytes)
            .expect("unedited snapshot restores");
        let contact = edited
            .contacts
            .iter_mut()
            .find(|c| c.alive)
            .expect("the spheres share a contact");
        contact.sim.flags ^= flags;
        let bytes = edited.save_snapshot().expect("valid test fixture");
        World::new(WorldDef::default()).restore_snapshot(&bytes).is_ok()
    }

    #[test]
    fn contact_flags_must_agree_with_the_touching_state() {
        let apart = sphere_pair(0.05);
        let overlapping = sphere_pair(-0.1);
        for (world, touching) in [(&apart, false), (&overlapping, true)] {
            let contact = world.contacts.iter().find(|c| c.alive);
            assert_eq!(contact.map(|c| c.touching), Some(touching));
            assert!(restores_with_flipped(world, 0));
            for flag in [
                SIM_TOUCHING,
                SIM_DISJOINT,
                SIM_STARTED_TOUCHING,
                SIM_STOPPED_TOUCHING,
            ] {
                assert!(!restores_with_flipped(world, flag), "accepted flag {flag:#x}");
            }
        }
    }
}

#[cfg(test)]
mod contact_link_tests {
    use super::*;
    use crate::ShapeDef;

    const DT: f32 = 1.0 / 60.0;

    /// Dynamic spheres of radius 0.5 at `centers`, without gravity or sleep, stepped once.
    fn spheres(centers: &[Vec3]) -> World {
        let mut world = World::new(WorldDef {
            gravity: Vec3::ZERO,
            enable_sleep: false,
            ..WorldDef::default()
        });
        for &center in centers {
            let ball = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
            world
                .create_body(&BodyDef::new(BodyType::Dynamic, center, ball))
                .expect("valid test fixture");
        }
        world.step(DT);
        world
    }

    /// One pair whose boxes overlap while the spheres are apart: a live, non-touching contact.
    fn apart_pair() -> World {
        let world = spheres(&[Vec3::ZERO, Vec3::new(0.8, 0.8, 0.0)]);
        assert!(world.contacts[0].alive && !world.contacts[0].touching);
        world
    }

    /// Two touching pairs far from each other, one contact and one island each.
    fn two_touching_pairs() -> World {
        let world = spheres(&[
            Vec3::ZERO,
            Vec3::new(0.95, 0.0, 0.0),
            Vec3::new(20.0, 0.0, 0.0),
            Vec3::new(20.95, 0.0, 0.0),
        ]);
        assert_eq!(world.contacts.len(), 2);
        assert!(world.contacts.iter().all(|c| c.alive && c.touching));
        assert_ne!(world.contacts[0].island_id, world.contacts[1].island_id);
        world
    }

    /// Saves `world` and loads the bytes. An accepted world is stepped, so a link the loader misses
    /// also shows what it does to the step.
    fn load_and_step(world: &World) -> Result<(), String> {
        let bytes = state::to_bytes(world).expect("valid test fixture");
        let mut loaded: World =
            state::from_bytes(&bytes, DetReadLimits::DEFAULT).map_err(|e| e.to_string())?;
        loaded.step(DT);
        Ok(())
    }

    #[track_caller]
    fn assert_refused(world: &World, field: &str) {
        let error = load_and_step(world).expect_err("an inconsistent contact link must be refused");
        assert!(error.contains(field), "`{error}` does not name `{field}`");
    }

    #[test]
    fn unmodified_fixtures_load_and_step() {
        load_and_step(&apart_pair()).expect("non-touching pair loads");
        load_and_step(&two_touching_pairs()).expect("touching pairs load");
    }

    /// The narrow phase compares against its own touching flag, so a contact it calls touching while
    /// the world does not reports "stopped touching" and is unlinked from an island it never joined.
    #[test]
    fn touching_flag_on_an_unlinked_contact_is_refused() {
        let mut world = apart_pair();
        let sim = &mut world.contacts[0].sim;
        sim.flags |= SIM_TOUCHING;
        // Without a cached pose the next step runs the narrow phase instead of recycling.
        sim.flags &= !RELATIVE_TRANSFORM_VALID;
        assert_refused(&world, "sim flags");
    }

    /// The opposite mismatch makes the step link an already linked contact a second time.
    #[test]
    fn missing_touching_flag_on_a_linked_contact_is_refused() {
        let mut world = two_touching_pairs();
        world.contacts[0].sim.flags &= !(SIM_TOUCHING | RELATIVE_TRANSFORM_VALID);
        assert_refused(&world, "sim flags");
    }

    #[test]
    fn pending_transition_flags_are_refused() {
        for flag in [SIM_DISJOINT, SIM_STARTED_TOUCHING, SIM_STOPPED_TOUCHING] {
            for mut world in [apart_pair(), two_touching_pairs()] {
                world.contacts[0].sim.flags |= flag;
                assert_refused(&world, "sim flags");
            }
        }
    }

    /// Two contacts claim one island slot: the island lists only the first of them.
    #[test]
    fn island_slot_naming_another_contact_is_refused() {
        let mut world = two_touching_pairs();
        let (island_id, island_index) = (world.contacts[0].island_id, world.contacts[0].island_index);
        let own = world.contacts[1].island_id;
        world.islands[own as usize].contacts.clear();
        world.contacts[1].island_id = island_id;
        world.contacts[1].island_index = island_index;
        assert_refused(&world, "island_index");
    }

    /// Each contact is linked, in both directions, to the island of the other pair's bodies.
    #[test]
    fn contact_in_an_island_without_its_bodies_is_refused() {
        let mut world = two_touching_pairs();
        let (a, b) = (world.contacts[0].island_id, world.contacts[1].island_id);
        world.contacts[0].island_id = b;
        world.contacts[1].island_id = a;
        let from_a = std::mem::take(&mut world.islands[a as usize].contacts);
        let from_b = std::mem::replace(&mut world.islands[b as usize].contacts, from_a);
        world.islands[a as usize].contacts = from_b;
        assert_refused(&world, "island_id");
    }

    /// A touching contact listed in the disabled set would never be updated or solved, yet its island
    /// still releases it from the constraint graph when it falls asleep.
    #[test]
    fn touching_contact_outside_its_islands_set_is_refused() {
        let mut world = two_touching_pairs();
        world.remove_contact_from_graph(0);
        world.push_contact_to_set(DISABLED_SET, 0);
        assert_refused(&world, "set_index");
    }

    /// Two boxes asleep side by side on the ground. The gap between them is wider than the contact
    /// margin and narrower than the broadphase one, so their non-touching contact is parked in the
    /// disabled set.
    fn sleeping_with_a_parked_contact() -> World {
        let mut world = World::new(WorldDef::default());
        let ground = ShapeDef::new(Shape::half_space(Vec3::Y, 0.0));
        world
            .create_body(&BodyDef::new(BodyType::Static, Vec3::ZERO, ground))
            .expect("valid test fixture");
        for x in [0.0, 1.03] {
            let cube = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
            world
                .create_body(&BodyDef::new(BodyType::Dynamic, Vec3::new(x, 0.5, 0.0), cube))
                .expect("valid test fixture");
        }
        for _ in 0..240 {
            world.step(DT);
        }
        world
    }

    #[test]
    fn sleeping_world_with_a_parked_contact_loads_and_misplaced_ones_are_refused() {
        let world = sleeping_with_a_parked_contact();
        let parked = world
            .contacts
            .iter()
            .position(|c| c.alive && !c.touching)
            .expect("the boxes keep a non-touching contact") as i32;
        assert_eq!(world.contacts[parked as usize].set_index, DISABLED_SET);
        load_and_step(&world).expect("a sleeping world loads");

        let sleeping = world.bodies[1].set_index;
        assert!(sleeping >= FIRST_SLEEPING_SET);
        for set in [sleeping, AWAKE_SET] {
            let mut moved: World = {
                let bytes = state::to_bytes(&world).expect("valid test fixture");
                state::from_bytes(&bytes, DetReadLimits::DEFAULT).expect("valid test fixture")
            };
            let local = moved.contacts[parked as usize].local_index;
            moved.remove_contact_from_set(DISABLED_SET, local);
            moved.push_contact_to_set(set, parked);
            assert_refused(&moved, "set_index");
        }
    }

    #[test]
    fn rejected_parked_contact_preserves_the_world_when_one_body_is_awake() {
        let sleeping = sleeping_with_a_parked_contact();
        let &[id] = sleeping.sets[DISABLED_SET as usize].contacts.as_slice() else {
            panic!("the gap between the boxes leaves one parked contact");
        };
        let contact = &sleeping.contacts[id as usize];
        let a = BodyId::from_raw(contact.body_a());
        let b = BodyId::from_raw(contact.body_b());
        for (awake, asleep) in [(a, b), (b, a)] {
            let mut control = sleeping.clone();
            control.wake_body(awake);
            assert!(control.is_awake(awake));
            assert!(!control.is_awake(asleep));
            let contact = &control.contacts[id as usize];
            assert_eq!(contact.set_index, AWAKE_SET);

            let valid = control.save_snapshot().expect("mixed sleep state");
            let mut running = World::new(WorldDef::default());
            running.restore_snapshot(&valid).expect("valid contact");

            // Move both ends of the set link before framing so the checksum and local index agree.
            let mut misplaced = control.clone();
            misplaced.remove_contact_from_set(AWAKE_SET, contact.local_index);
            misplaced.push_contact_to_set(DISABLED_SET, id);
            let frame = misplaced.save_snapshot().expect("frame the misplaced contact");
            let error = running.restore_snapshot(&frame).expect_err("parked contact");
            assert_eq!(error.code(), "bad_value");
            assert!(error.to_string().contains("set_index"), "{error}");
            assert_eq!(running.save_snapshot().expect("unchanged world"), valid);
            running.step(DT);
            control.step(DT);
            assert_eq!(running.state_hash(), control.state_hash());
        }
    }
}
