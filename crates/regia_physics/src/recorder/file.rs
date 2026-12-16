// SPDX-License-Identifier: MPL-2.0
//! `.physrec` version 1: a capture file another machine can open without the project.
//!
//! The bytes are little-endian and carry no host `size_of`, so a file written on one
//! architecture reads on another. Segments and the byte estimate are rebuilt by
//! [`Capture::push_frame`](super::Capture::push_frame) rather than stored. A count that cannot
//! fit in the bytes still unread is refused before any buffer for it is allocated.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_app::prelude::Entity;
use regia_core::math::{Quat, Vec3};

use super::{
    BodyRecord, BroadphaseRecord, Capture, CharacterRecord, ContactRecord, DEFAULT_CAP_BYTES, JointRecord,
    QueryHit, QueryRecord, RecordChannels, RecordedBodyKind, RecordedJointKind, RecordedQueryKind,
    ShapeRecord, StepFrame, UserDrawRecord, UserShape,
};

/// Registry name of the capture file.
pub const PHYSREC_FORMAT: &str = "physrec";
/// The only version this reader accepts.
pub const PHYSREC_VERSION: u32 = 1;
/// Largest `.physrec` file [`read_physrec_file`] reads from disk (256 MiB).
pub const MAX_PHYSREC_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Four bytes at the start of every file.
const MAGIC: &[u8; 4] = b"RGPR";
/// Largest record count stored in one frame array. A larger count is not a capture this writer emits.
const MAX_RECORDS: u32 = 65_536;
/// Longest string stored in one field (a tag, a shape name, a label, the source).
const MAX_STRING: usize = 1024 * 1024;
/// Per-process sequence counter for temporary save files beside the target path.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Minimum encoded size of one record, used to reject a count before allocating.
const MIN_BODY: usize = 66;
const MIN_SHAPE: usize = 54;
const MIN_CONTACT: usize = 36;
const MIN_JOINT: usize = 64;
const MIN_QUERY: usize = 41;
const MIN_CHARACTER: usize = 45;
const MIN_BROADPHASE: usize = 25;
const MIN_USER: usize = 38;
const MIN_FRAME: usize = 52;

/// Why a `.physrec` could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhysrecError {
    /// The file ended inside a field.
    Truncated,
    /// The first four bytes are not the capture magic.
    BadMagic,
    /// The version is not [`PHYSREC_VERSION`].
    BadVersion(u32),
    /// A field is present but not a capture (bad enum, bad text, a count that cannot fit, trailing bytes).
    Corrupt,
    /// The capture has no frames to write.
    Empty,
    /// The filesystem refused the read or the write.
    Io(String),
}

impl PhysrecError {
    /// Stable agent code: `physrec_truncated`, `physrec_bad_magic`, `physrec_bad_version`,
    /// `physrec_corrupt`, `capture_empty` or `capture_open_io`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Truncated => "physrec_truncated",
            Self::BadMagic => "physrec_bad_magic",
            Self::BadVersion(_) => "physrec_bad_version",
            Self::Corrupt => "physrec_corrupt",
            Self::Empty => "capture_empty",
            Self::Io(_) => "capture_open_io",
        }
    }
}

impl std::fmt::Display for PhysrecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => f.write_str("capture file ended early"),
            Self::BadMagic => f.write_str("capture file does not start with the capture magic"),
            Self::BadVersion(v) => write!(f, "capture file version {v} is not supported"),
            Self::Corrupt => f.write_str("capture file is not a valid capture"),
            Self::Empty => f.write_str("capture has no recorded steps"),
            Self::Io(msg) => write!(f, "capture file could not be read or written: {msg}"),
        }
    }
}

impl std::error::Error for PhysrecError {}

/// Ordered description of the version-1 layout. The format check hashes these bytes.
#[must_use]
pub fn physrec_schema_fingerprint() -> String {
    PHYSREC_SCHEMA.to_owned()
}

/// No older version exists, so nothing migrates into version 1.
#[must_use]
pub fn physrec_migration_sources() -> Vec<u32> {
    Vec::new()
}

const PHYSREC_SCHEMA: &str = "\
physrec v1 magic=RGPR version=u32le id=u64le source=u32+utf8 channels=u8 \
bit0=bodies bit1=shapes bit2=contacts bit3=joints bit4=queries bit5=characters bit6=broadphase bit7=user \
cap_bytes=u64le frame_count=u32 \
frame=step:u64 dt:f32 wall_secs:f64 \
bodies:u32 body=entity:u64 kind:u8 translation:v3 rotation:quat linvel:v3 angvel:v3 sleeping:u8 mass:f32 \
shapes:u32 shape=collider:u64 body:optentity shape:str half:v3 local_translation:v3 local_rotation:quat sensor:u8 \
contacts:u32 contact=c1:opt c2:opt b1:opt b2:opt point:v3 normal:v3 distance:f32 impulse:f32 \
joints:u32 joint=entity:u64 kind:u8 b1:opt b2:opt anchor1:v3 anchor2:v3 error:f32 linear:v3 angular:v3 broken:u8 \
queries:u32 query=kind:u8 tag:str origin:v3 direction:v3 max_distance:f32 filter_mask:u32 hits:u32 \
hit=entity:opt point:v3 normal:v3 distance:f32 \
characters:u32 character=entity:u64 desired:v3 applied:v3 grounded:u8 translation:v3 \
broadphase:u32 broad=collider:opt min:v3 max:v3 \
user:u32 user=tag:str rgba:4f32 entity:opt shape:u8 \
shape0=sphere center:v3 radius:f32 shape1=box center:v3 half:v3 rotation:quat \
shape2=line from:v3 to:v3 shape3=arrow from:v3 to:v3 shape4=text at:v3 text:str \
optentity=u8(0 none,1 some+u64) v3=3f32le quat=4f32le str=u32le+utf8";

/// The one-frame capture used as the format fixture. Empty lists, so the bytes do not depend on
/// how an entity id is laid out.
#[must_use]
pub fn canonical_physrec_bytes() -> Vec<u8> {
    let mut capture = Capture::new(1, "editor", RecordChannels::default(), 4096);
    let frame = StepFrame {
        step: 1,
        dt: 0.02,
        wall_secs: 0.0,
        ..StepFrame::default()
    };
    if !capture.push_frame(frame) {
        return Vec::new();
    }
    write_physrec(&capture).unwrap_or_default()
}

/// Encodes `capture`. Fails when it has no frames or a string is longer than the format allows.
pub fn write_physrec(capture: &Capture) -> Result<Vec<u8>, PhysrecError> {
    if capture.frames.is_empty() {
        return Err(PhysrecError::Empty);
    }
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    put_u32(&mut out, PHYSREC_VERSION);
    put_u64(&mut out, capture.id);
    put_str(&mut out, &capture.source)?;
    out.push(pack_channels(capture.channels));
    put_u64(&mut out, capture.cap_bytes);
    let count = u32::try_from(capture.frames.len()).map_err(|_| PhysrecError::Corrupt)?;
    put_u32(&mut out, count);
    for frame in &capture.frames {
        put_frame(&mut out, frame)?;
    }
    Ok(out)
}

/// Writes `capture` to `path` by writing a temporary file beside it and renaming it into place.
pub fn write_physrec_file(path: &Path, capture: &Capture) -> Result<(), PhysrecError> {
    let bytes = write_physrec(capture)?;
    let tmp = temp_beside(path);
    std::fs::write(&tmp, bytes).map_err(|e| PhysrecError::Io(e.to_string()))?;
    match replace_file(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(PhysrecError::Io(e.to_string()))
        }
    }
}

/// Decodes a capture. The error distinguishes a short file, a wrong magic, a wrong version and a
/// structurally invalid file.
pub fn read_physrec(bytes: &[u8]) -> Result<Capture, PhysrecError> {
    if bytes.len() < 4 {
        return Err(PhysrecError::Truncated);
    }
    if &bytes[..4] != MAGIC {
        return Err(PhysrecError::BadMagic);
    }
    let mut reader = Reader { bytes, at: 4 };
    if reader.rest() < 4 {
        return Err(PhysrecError::Truncated);
    }
    let version = reader.u32()?;
    if version != PHYSREC_VERSION {
        return Err(PhysrecError::BadVersion(version));
    }
    let id = reader.u64()?;
    let source = reader.string()?;
    let channels = unpack_channels(reader.u8()?);
    let cap_bytes = reader.u64()?;
    let frames = reader.frame_count()?;
    if frames == 0 {
        return Err(PhysrecError::Empty);
    }
    let mut capture = Capture::new(id, source, channels, cap_bytes);
    for _ in 0..frames {
        let frame = reader.frame()?;
        if !capture.push_frame_within(frame, DEFAULT_CAP_BYTES) {
            return Err(PhysrecError::Corrupt);
        }
    }
    if reader.rest() != 0 {
        return Err(PhysrecError::Corrupt);
    }
    Ok(capture)
}

/// Reads a capture file from `path`. Refuses files larger than [`MAX_PHYSREC_FILE_BYTES`]
/// before reading them into memory.
pub fn read_physrec_file(path: &Path) -> Result<Capture, PhysrecError> {
    let file = std::fs::File::open(path).map_err(|e| PhysrecError::Io(e.to_string()))?;
    let meta = file.metadata().map_err(|e| PhysrecError::Io(e.to_string()))?;
    if meta.len() > MAX_PHYSREC_FILE_BYTES {
        return Err(PhysrecError::Corrupt);
    }
    let mut bytes = Vec::new();
    file.take(MAX_PHYSREC_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| PhysrecError::Io(e.to_string()))?;
    if bytes.len() as u64 > MAX_PHYSREC_FILE_BYTES {
        return Err(PhysrecError::Corrupt);
    }
    read_physrec(&bytes)
}

fn temp_beside(path: &Path) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{}.{seq}.tmp", std::process::id()));
    PathBuf::from(name)
}

fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    match std::fs::rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            std::fs::rename(tmp, path)
        }
        Err(err) => Err(err),
    }
}

fn pack_channels(c: RecordChannels) -> u8 {
    let mut bits = 0u8;
    if c.bodies {
        bits |= 1 << 0;
    }
    if c.shapes {
        bits |= 1 << 1;
    }
    if c.contacts {
        bits |= 1 << 2;
    }
    if c.joints {
        bits |= 1 << 3;
    }
    if c.queries {
        bits |= 1 << 4;
    }
    if c.characters {
        bits |= 1 << 5;
    }
    if c.broadphase {
        bits |= 1 << 6;
    }
    if c.user {
        bits |= 1 << 7;
    }
    bits
}

fn unpack_channels(bits: u8) -> RecordChannels {
    RecordChannels {
        bodies: bits & (1 << 0) != 0,
        shapes: bits & (1 << 1) != 0,
        contacts: bits & (1 << 2) != 0,
        joints: bits & (1 << 3) != 0,
        queries: bits & (1 << 4) != 0,
        characters: bits & (1 << 5) != 0,
        broadphase: bits & (1 << 6) != 0,
        user: bits & (1 << 7) != 0,
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_f32(out: &mut Vec<u8>, v: f32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_f64(out: &mut Vec<u8>, v: f64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_v3(out: &mut Vec<u8>, v: Vec3) {
    put_f32(out, v.x);
    put_f32(out, v.y);
    put_f32(out, v.z);
}

fn put_quat(out: &mut Vec<u8>, q: Quat) {
    put_f32(out, q.x);
    put_f32(out, q.y);
    put_f32(out, q.z);
    put_f32(out, q.w);
}

fn put_str(out: &mut Vec<u8>, text: &str) -> Result<(), PhysrecError> {
    let len = u32::try_from(text.len()).map_err(|_| PhysrecError::Corrupt)?;
    if text.len() > MAX_STRING {
        return Err(PhysrecError::Corrupt);
    }
    put_u32(out, len);
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn put_entity(out: &mut Vec<u8>, entity: Entity) {
    put_u64(out, entity.to_bits());
}

fn put_opt_entity(out: &mut Vec<u8>, entity: Option<Entity>) {
    match entity {
        None => out.push(0),
        Some(entity) => {
            out.push(1);
            put_entity(out, entity);
        }
    }
}

fn put_frame(out: &mut Vec<u8>, frame: &StepFrame) -> Result<(), PhysrecError> {
    put_u64(out, frame.step);
    put_f32(out, frame.dt);
    put_f64(out, frame.wall_secs);
    put_list(out, &frame.bodies, put_body)?;
    put_list(out, &frame.shapes, put_shape)?;
    put_list(out, &frame.contacts, put_contact)?;
    put_list(out, &frame.joints, put_joint)?;
    put_list(out, &frame.queries, put_query)?;
    put_list(out, &frame.characters, put_character)?;
    put_list(out, &frame.broadphase, put_broadphase)?;
    put_list(out, &frame.user, put_user)?;
    Ok(())
}

fn put_list<T>(
    out: &mut Vec<u8>,
    items: &[T],
    put: fn(&mut Vec<u8>, &T) -> Result<(), PhysrecError>,
) -> Result<(), PhysrecError> {
    let count = u32::try_from(items.len()).map_err(|_| PhysrecError::Corrupt)?;
    if count > MAX_RECORDS {
        return Err(PhysrecError::Corrupt);
    }
    put_u32(out, count);
    for item in items {
        put(out, item)?;
    }
    Ok(())
}

fn put_body(out: &mut Vec<u8>, body: &BodyRecord) -> Result<(), PhysrecError> {
    put_entity(out, body.entity);
    out.push(body_kind_tag(body.kind));
    put_v3(out, body.translation);
    put_quat(out, body.rotation);
    put_v3(out, body.linvel);
    put_v3(out, body.angvel);
    out.push(u8::from(body.sleeping));
    put_f32(out, body.mass);
    Ok(())
}

fn put_shape(out: &mut Vec<u8>, shape: &ShapeRecord) -> Result<(), PhysrecError> {
    put_entity(out, shape.collider);
    put_opt_entity(out, shape.body);
    put_str(out, &shape.shape)?;
    put_v3(out, shape.half_extents);
    put_v3(out, shape.local_translation);
    put_quat(out, shape.local_rotation);
    out.push(u8::from(shape.sensor));
    Ok(())
}

fn put_contact(out: &mut Vec<u8>, contact: &ContactRecord) -> Result<(), PhysrecError> {
    put_opt_entity(out, contact.collider1);
    put_opt_entity(out, contact.collider2);
    put_opt_entity(out, contact.body1);
    put_opt_entity(out, contact.body2);
    put_v3(out, contact.point);
    put_v3(out, contact.normal);
    put_f32(out, contact.distance);
    put_f32(out, contact.impulse);
    Ok(())
}

fn put_joint(out: &mut Vec<u8>, joint: &JointRecord) -> Result<(), PhysrecError> {
    put_entity(out, joint.entity);
    out.push(joint_kind_tag(joint.kind));
    put_opt_entity(out, joint.body1);
    put_opt_entity(out, joint.body2);
    put_v3(out, joint.anchor1);
    put_v3(out, joint.anchor2);
    put_f32(out, joint.error);
    put_v3(out, joint.linear_impulse);
    put_v3(out, joint.angular_impulse);
    out.push(u8::from(joint.broken));
    Ok(())
}

fn put_query(out: &mut Vec<u8>, query: &QueryRecord) -> Result<(), PhysrecError> {
    out.push(query_kind_tag(query.kind));
    put_str(out, &query.tag)?;
    put_v3(out, query.origin);
    put_v3(out, query.direction);
    put_f32(out, query.max_distance);
    put_u32(out, query.filter_mask);
    put_list(out, &query.hits, put_hit)
}

fn put_hit(out: &mut Vec<u8>, hit: &QueryHit) -> Result<(), PhysrecError> {
    put_opt_entity(out, hit.entity);
    put_v3(out, hit.point);
    put_v3(out, hit.normal);
    put_f32(out, hit.distance);
    Ok(())
}

fn put_character(out: &mut Vec<u8>, character: &CharacterRecord) -> Result<(), PhysrecError> {
    put_entity(out, character.entity);
    put_v3(out, character.desired);
    put_v3(out, character.applied);
    out.push(u8::from(character.grounded));
    put_v3(out, character.translation);
    Ok(())
}

fn put_broadphase(out: &mut Vec<u8>, record: &BroadphaseRecord) -> Result<(), PhysrecError> {
    put_opt_entity(out, record.collider);
    put_v3(out, record.min);
    put_v3(out, record.max);
    Ok(())
}

fn put_user(out: &mut Vec<u8>, draw: &UserDrawRecord) -> Result<(), PhysrecError> {
    put_str(out, &draw.tag)?;
    for channel in draw.color {
        put_f32(out, channel);
    }
    put_opt_entity(out, draw.entity);
    match &draw.shape {
        UserShape::Sphere { center, radius } => {
            out.push(0);
            put_v3(out, *center);
            put_f32(out, *radius);
        }
        UserShape::Box {
            center,
            half_extents,
            rotation,
        } => {
            out.push(1);
            put_v3(out, *center);
            put_v3(out, *half_extents);
            put_quat(out, *rotation);
        }
        UserShape::Line { from, to } => {
            out.push(2);
            put_v3(out, *from);
            put_v3(out, *to);
        }
        UserShape::Arrow { from, to } => {
            out.push(3);
            put_v3(out, *from);
            put_v3(out, *to);
        }
        UserShape::Text { at, text } => {
            out.push(4);
            put_v3(out, *at);
            put_str(out, text)?;
        }
    }
    Ok(())
}

fn body_kind_tag(kind: RecordedBodyKind) -> u8 {
    match kind {
        RecordedBodyKind::Dynamic => 0,
        RecordedBodyKind::Kinematic => 1,
        RecordedBodyKind::Static => 2,
    }
}

fn joint_kind_tag(kind: RecordedJointKind) -> u8 {
    match kind {
        RecordedJointKind::Fixed => 0,
        RecordedJointKind::Revolute => 1,
        RecordedJointKind::Prismatic => 2,
        RecordedJointKind::Spherical => 3,
        RecordedJointKind::Distance => 4,
        RecordedJointKind::SwingTwist => 5,
        RecordedJointKind::Unknown => 6,
    }
}

fn query_kind_tag(kind: RecordedQueryKind) -> u8 {
    match kind {
        RecordedQueryKind::Ray => 0,
        RecordedQueryKind::ShapeCast => 1,
        RecordedQueryKind::Overlap => 2,
        RecordedQueryKind::Point => 3,
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], PhysrecError> {
        if self.rest() < n {
            return Err(PhysrecError::Truncated);
        }
        let start = self.at;
        self.at += n;
        Ok(&self.bytes[start..self.at])
    }

    fn u8(&mut self) -> Result<u8, PhysrecError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, PhysrecError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> Result<u64, PhysrecError> {
        let b = self.take(8)?;
        let mut buf = [0u8; 8];
        buf.copy_from_slice(b);
        Ok(u64::from_le_bytes(buf))
    }

    fn f32(&mut self) -> Result<f32, PhysrecError> {
        let b = self.take(4)?;
        Ok(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn f64(&mut self) -> Result<f64, PhysrecError> {
        let b = self.take(8)?;
        let mut buf = [0u8; 8];
        buf.copy_from_slice(b);
        Ok(f64::from_le_bytes(buf))
    }

    fn v3(&mut self) -> Result<Vec3, PhysrecError> {
        Ok(Vec3::new(self.f32()?, self.f32()?, self.f32()?))
    }

    fn quat(&mut self) -> Result<Quat, PhysrecError> {
        Ok(Quat::from_xyzw(
            self.f32()?,
            self.f32()?,
            self.f32()?,
            self.f32()?,
        ))
    }

    fn string(&mut self) -> Result<String, PhysrecError> {
        let n = self.u32()? as usize;
        if n > MAX_STRING {
            return Err(PhysrecError::Corrupt);
        }
        if n > self.rest() {
            return Err(PhysrecError::Truncated);
        }
        let bytes = self.take(n)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| PhysrecError::Corrupt)
    }

    fn entity(&mut self) -> Result<Entity, PhysrecError> {
        Entity::try_from_bits(self.u64()?).ok_or(PhysrecError::Corrupt)
    }

    fn opt_entity(&mut self) -> Result<Option<Entity>, PhysrecError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.entity()?)),
            _ => Err(PhysrecError::Corrupt),
        }
    }

    /// How many frames follow. The count is refused before a buffer exists when the unread bytes
    /// cannot hold that many minimum-size frames. There is no fixed frame cap: a long capture of
    /// small frames still loads, and a hostile count fails this fit check.
    fn frame_count(&mut self) -> Result<usize, PhysrecError> {
        let n = self.u32()? as usize;
        if n > 0 && self.rest() / MIN_FRAME < n {
            return Err(PhysrecError::Corrupt);
        }
        Ok(n)
    }

    /// A count that fits in the unread bytes. An impossible count is rejected before a buffer exists.
    fn count(&mut self, min_record: usize) -> Result<usize, PhysrecError> {
        let n = self.u32()?;
        if n > MAX_RECORDS {
            return Err(PhysrecError::Corrupt);
        }
        let n = n as usize;
        if min_record > 0 && n > 0 && self.rest() / min_record < n {
            return Err(PhysrecError::Corrupt);
        }
        Ok(n)
    }

    fn frame(&mut self) -> Result<StepFrame, PhysrecError> {
        let step = self.u64()?;
        let dt = self.f32()?;
        let wall_secs = self.f64()?;
        let bodies = self.bodies()?;
        let shapes = self.shapes()?;
        let contacts = self.contacts()?;
        let joints = self.joints()?;
        let queries = self.queries()?;
        let characters = self.characters()?;
        let broadphase = self.broadphase()?;
        let user = self.user_draws()?;
        Ok(StepFrame {
            segment: 0,
            step,
            dt,
            wall_secs,
            bodies,
            shapes,
            contacts,
            joints,
            queries,
            characters,
            broadphase,
            user,
        })
    }

    fn bodies(&mut self) -> Result<Vec<BodyRecord>, PhysrecError> {
        let n = self.count(MIN_BODY)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(BodyRecord {
                entity: self.entity()?,
                kind: body_kind(self.u8()?)?,
                translation: self.v3()?,
                rotation: self.quat()?,
                linvel: self.v3()?,
                angvel: self.v3()?,
                sleeping: flag(self.u8()?)?,
                mass: self.f32()?,
            });
        }
        Ok(out)
    }

    fn shapes(&mut self) -> Result<Vec<ShapeRecord>, PhysrecError> {
        let n = self.count(MIN_SHAPE)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(ShapeRecord {
                collider: self.entity()?,
                body: self.opt_entity()?,
                shape: self.string()?,
                half_extents: self.v3()?,
                local_translation: self.v3()?,
                local_rotation: self.quat()?,
                sensor: flag(self.u8()?)?,
            });
        }
        Ok(out)
    }

    fn contacts(&mut self) -> Result<Vec<ContactRecord>, PhysrecError> {
        let n = self.count(MIN_CONTACT)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(ContactRecord {
                collider1: self.opt_entity()?,
                collider2: self.opt_entity()?,
                body1: self.opt_entity()?,
                body2: self.opt_entity()?,
                point: self.v3()?,
                normal: self.v3()?,
                distance: self.f32()?,
                impulse: self.f32()?,
            });
        }
        Ok(out)
    }

    fn joints(&mut self) -> Result<Vec<JointRecord>, PhysrecError> {
        let n = self.count(MIN_JOINT)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(JointRecord {
                entity: self.entity()?,
                kind: joint_kind(self.u8()?)?,
                body1: self.opt_entity()?,
                body2: self.opt_entity()?,
                anchor1: self.v3()?,
                anchor2: self.v3()?,
                error: self.f32()?,
                linear_impulse: self.v3()?,
                angular_impulse: self.v3()?,
                broken: flag(self.u8()?)?,
            });
        }
        Ok(out)
    }

    fn queries(&mut self) -> Result<Vec<QueryRecord>, PhysrecError> {
        let n = self.count(MIN_QUERY)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let kind = query_kind(self.u8()?)?;
            let tag = self.string()?;
            let origin = self.v3()?;
            let direction = self.v3()?;
            let max_distance = self.f32()?;
            let filter_mask = self.u32()?;
            let hits_n = self.count(MIN_HIT)?;
            let mut hits = Vec::with_capacity(hits_n);
            for _ in 0..hits_n {
                hits.push(QueryHit {
                    entity: self.opt_entity()?,
                    point: self.v3()?,
                    normal: self.v3()?,
                    distance: self.f32()?,
                });
            }
            out.push(QueryRecord {
                kind,
                tag,
                origin,
                direction,
                max_distance,
                filter_mask,
                hits,
            });
        }
        Ok(out)
    }

    fn characters(&mut self) -> Result<Vec<CharacterRecord>, PhysrecError> {
        let n = self.count(MIN_CHARACTER)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(CharacterRecord {
                entity: self.entity()?,
                desired: self.v3()?,
                applied: self.v3()?,
                grounded: flag(self.u8()?)?,
                translation: self.v3()?,
            });
        }
        Ok(out)
    }

    fn broadphase(&mut self) -> Result<Vec<BroadphaseRecord>, PhysrecError> {
        let n = self.count(MIN_BROADPHASE)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(BroadphaseRecord {
                collider: self.opt_entity()?,
                min: self.v3()?,
                max: self.v3()?,
            });
        }
        Ok(out)
    }

    fn user_draws(&mut self) -> Result<Vec<UserDrawRecord>, PhysrecError> {
        let n = self.count(MIN_USER)?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let tag = self.string()?;
            let color = [self.f32()?, self.f32()?, self.f32()?, self.f32()?];
            let entity = self.opt_entity()?;
            let shape = match self.u8()? {
                0 => UserShape::Sphere {
                    center: self.v3()?,
                    radius: self.f32()?,
                },
                1 => UserShape::Box {
                    center: self.v3()?,
                    half_extents: self.v3()?,
                    rotation: self.quat()?,
                },
                2 => UserShape::Line {
                    from: self.v3()?,
                    to: self.v3()?,
                },
                3 => UserShape::Arrow {
                    from: self.v3()?,
                    to: self.v3()?,
                },
                4 => UserShape::Text {
                    at: self.v3()?,
                    text: self.string()?,
                },
                _ => return Err(PhysrecError::Corrupt),
            };
            out.push(UserDrawRecord {
                tag,
                color,
                entity,
                shape,
            });
        }
        Ok(out)
    }
}

const MIN_HIT: usize = 29;

fn flag(byte: u8) -> Result<bool, PhysrecError> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(PhysrecError::Corrupt),
    }
}

fn body_kind(tag: u8) -> Result<RecordedBodyKind, PhysrecError> {
    match tag {
        0 => Ok(RecordedBodyKind::Dynamic),
        1 => Ok(RecordedBodyKind::Kinematic),
        2 => Ok(RecordedBodyKind::Static),
        _ => Err(PhysrecError::Corrupt),
    }
}

fn joint_kind(tag: u8) -> Result<RecordedJointKind, PhysrecError> {
    match tag {
        0 => Ok(RecordedJointKind::Fixed),
        1 => Ok(RecordedJointKind::Revolute),
        2 => Ok(RecordedJointKind::Prismatic),
        3 => Ok(RecordedJointKind::Spherical),
        4 => Ok(RecordedJointKind::Distance),
        5 => Ok(RecordedJointKind::SwingTwist),
        6 => Ok(RecordedJointKind::Unknown),
        _ => Err(PhysrecError::Corrupt),
    }
}

fn query_kind(tag: u8) -> Result<RecordedQueryKind, PhysrecError> {
    match tag {
        0 => Ok(RecordedQueryKind::Ray),
        1 => Ok(RecordedQueryKind::ShapeCast),
        2 => Ok(RecordedQueryKind::Overlap),
        3 => Ok(RecordedQueryKind::Point),
        _ => Err(PhysrecError::Corrupt),
    }
}
