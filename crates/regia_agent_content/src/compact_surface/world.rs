// SPDX-License-Identifier: MPL-2.0
//! Integer boxes and an all-or-nothing act batch (ADR-15789).
//!
//! A snapshot is the bytes `CSW1`, a little-endian object count, then each object in id
//! order: a length byte, the id, then `x y z hx hy hz` as little-endian `i32`. Rollback
//! decodes those bytes and checks that encoding them again yields the same string, so a
//! snapshot that drops a field cannot restore.

use std::collections::{BTreeMap, VecDeque};

/// Objects kept in one compact scene.
pub const MAX_OBJECTS: usize = 256;
/// Acts applied by one batch.
pub const MAX_ACTS: usize = 64;
/// Undo checkpoints kept after successful batches. The oldest is dropped past this.
pub const MAX_UNDO: usize = 32;
/// Largest absolute center coordinate, inclusive.
pub const COORD_LIMIT: i32 = 1_000_000;
/// Smallest half extent. A zero extent would vanish from the section sweep.
pub const MIN_EXTENT: i32 = 1;
/// Largest half extent, inclusive.
pub const MAX_EXTENT: i32 = 1_000_000;

const MAGIC: &[u8] = b"CSW1";

/// Why a compact-scene call failed. [`CompactError::code`] is the protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactError {
    /// `verb` is not `spawn`, `move` or `remove`.
    UnknownVerb,
    /// The id is not in the scene.
    UnknownObject {
        /// The missing id.
        id: String,
    },
    /// `spawn` names an id that already exists.
    DuplicateId {
        /// The id that was already present.
        id: String,
    },
    /// The id is not `[a-z][a-z0-9_]{0,15}`.
    BadId,
    /// A coordinate or extent is not an integer that fits `i32`.
    BadNumber,
    /// A half extent is outside `1..=1_000_000`.
    BadExtent,
    /// A center is outside `±1_000_000`, or the center plus the half extent overflows `i32`.
    CoordRange,
    /// The batch has no acts. An empty batch does not push an undo checkpoint.
    EmptyBatch,
    /// The batch is longer than [`MAX_ACTS`].
    BatchTooLong,
    /// The scene already holds [`MAX_OBJECTS`].
    TooManyObjects,
    /// Act `index` failed. Every act in the batch was undone.
    RolledBack {
        /// Index of the act that failed, starting at 0.
        index: usize,
        /// Why that act failed.
        cause: Box<CompactError>,
    },
    /// `undo` was called with an empty checkpoint stack.
    NoCheckpoint,
    /// `compact.query` `kind` is not one of the documented kinds.
    UnknownKind,
    /// `kind: method` names a method that is not in the built-in table.
    UnknownMethod,
    /// `axis` is not `x`, `y` or `z`.
    BadAxis,
    /// Clearance needs two objects.
    NeedTwoObjects,
    /// A view's byte length is not `width * height * 4`.
    BadImage,
    /// A thumbnail edge is outside `1..=256`.
    ImageSize,
    /// The object has a field the call does not accept.
    UnknownField,
    /// The object is missing a required field, or `params` is not an object.
    BadArgs,
    /// Decoding a checkpoint and encoding it again did not reproduce the bytes.
    RestoreMismatch,
    /// A checkpoint's bytes are not a `CSW1` snapshot.
    BadCheckpoint,
}

impl CompactError {
    /// Stable protocol code: lowercase ASCII, digits and `_`.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownVerb => "compact_unknown_verb",
            Self::UnknownObject { .. } => "compact_unknown_object",
            Self::DuplicateId { .. } => "compact_duplicate_id",
            Self::BadId => "compact_bad_id",
            Self::BadNumber => "compact_bad_number",
            Self::BadExtent => "compact_bad_extent",
            Self::CoordRange => "compact_coord_range",
            Self::EmptyBatch => "compact_empty_batch",
            Self::BatchTooLong => "compact_batch_too_long",
            Self::TooManyObjects => "compact_too_many_objects",
            Self::RolledBack { .. } => "compact_batch_rolled_back",
            Self::NoCheckpoint => "compact_no_checkpoint",
            Self::UnknownKind => "compact_unknown_kind",
            Self::UnknownMethod => "compact_unknown_method",
            Self::BadAxis => "compact_bad_axis",
            Self::NeedTwoObjects => "compact_need_two_objects",
            Self::BadImage => "compact_bad_image",
            Self::ImageSize => "compact_image_size",
            Self::UnknownField => "compact_unknown_field",
            Self::BadArgs => "compact_bad_args",
            Self::RestoreMismatch => "compact_restore_mismatch",
            Self::BadCheckpoint => "compact_bad_checkpoint",
        }
    }
}

impl std::fmt::Display for CompactError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownVerb => write!(f, "verb must be spawn, move or remove"),
            Self::UnknownObject { id } => write!(f, "no object `{id}`"),
            Self::DuplicateId { id } => write!(f, "object `{id}` already exists"),
            Self::BadId => write!(f, "id must match [a-z][a-z0-9_]{{0,15}}"),
            Self::BadNumber => write!(f, "expected an integer"),
            Self::BadExtent => write!(f, "half extents must be 1..=1000000"),
            Self::CoordRange => write!(f, "coordinates must be within ±1000000"),
            Self::EmptyBatch => write!(f, "the batch has no acts"),
            Self::BatchTooLong => write!(f, "a batch holds at most {MAX_ACTS} acts"),
            Self::TooManyObjects => write!(f, "the scene holds at most {MAX_OBJECTS} objects"),
            Self::RolledBack { index, cause } => {
                write!(
                    f,
                    "act {index} failed ({}); the batch was rolled back",
                    cause.code()
                )
            }
            Self::NoCheckpoint => write!(f, "there is no undo checkpoint"),
            Self::UnknownKind => write!(f, "unknown query kind"),
            Self::UnknownMethod => write!(f, "unknown method"),
            Self::BadAxis => write!(f, "axis must be x, y or z"),
            Self::NeedTwoObjects => write!(f, "clearance needs two objects"),
            Self::BadImage => write!(f, "each view must be width*height*4 bytes"),
            Self::ImageSize => write!(f, "thumbnail edges must be 1..=256"),
            Self::UnknownField => write!(f, "unknown field"),
            Self::BadArgs => write!(f, "missing or invalid arguments"),
            Self::RestoreMismatch => write!(f, "the checkpoint did not round-trip"),
            Self::BadCheckpoint => write!(f, "the checkpoint is not a compact snapshot"),
        }
    }
}

impl std::error::Error for CompactError {}

/// One axis-aligned box. The center is `(x, y, z)` and the half extents are `(hx, hy, hz)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Solid {
    /// Center x.
    pub x: i32,
    /// Center y.
    pub y: i32,
    /// Center z.
    pub z: i32,
    /// Half extent on x. At least 1.
    pub hx: i32,
    /// Half extent on y. At least 1.
    pub hy: i32,
    /// Half extent on z. At least 1.
    pub hz: i32,
}

/// One act in a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// Insert a box. Fails when the id exists.
    Spawn {
        /// New id.
        id: String,
        /// Center x.
        x: i32,
        /// Center y.
        y: i32,
        /// Center z.
        z: i32,
        /// Half extent on x.
        hx: i32,
        /// Half extent on y.
        hy: i32,
        /// Half extent on z.
        hz: i32,
    },
    /// Move an existing box. Half extents stay put.
    Move {
        /// Existing id.
        id: String,
        /// New center x.
        x: i32,
        /// New center y.
        y: i32,
        /// New center z.
        z: i32,
    },
    /// Remove an existing box.
    Remove {
        /// Existing id.
        id: String,
    },
}

/// The prototype scene the compact tools edit. It is not the ECS world.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompactWorld {
    objects: BTreeMap<String, Solid>,
    undo: VecDeque<Vec<u8>>,
}

impl CompactWorld {
    /// An empty scene.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of objects.
    #[must_use]
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// Whether the scene has no objects.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Checkpoints a successful batch can still undo.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    /// The box named `id`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Solid> {
        self.objects.get(id)
    }

    /// Objects in id order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, Solid)> + '_ {
        self.objects.iter().map(|(id, solid)| (id.as_str(), *solid))
    }

    /// Canonical snapshot bytes. Object order is the id order.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.objects.len() * 32);
        out.extend_from_slice(MAGIC);
        let count = u32::try_from(self.objects.len()).unwrap_or(0);
        out.extend_from_slice(&count.to_le_bytes());
        for (id, solid) in &self.objects {
            let len = u8::try_from(id.len()).unwrap_or(0);
            out.push(len);
            let bytes = id.as_bytes();
            let take = usize::from(len).min(bytes.len());
            out.extend_from_slice(&bytes[..take]);
            for value in [solid.x, solid.y, solid.z, solid.hx, solid.hy, solid.hz] {
                out.extend_from_slice(&value.to_le_bytes());
            }
        }
        out
    }

    /// Decode a snapshot from [`Self::to_bytes`]. Extra bytes, a bad magic, a count above
    /// [`MAX_OBJECTS`], an id that is not strictly increasing, or a short buffer fail.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CompactError> {
        if bytes.len() < 8 || &bytes[..4] != MAGIC {
            return Err(CompactError::BadCheckpoint);
        }
        let count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let count = usize::try_from(count).map_err(|_| CompactError::BadCheckpoint)?;
        if count > MAX_OBJECTS {
            return Err(CompactError::BadCheckpoint);
        }
        let mut at = 8;
        let mut objects = BTreeMap::new();
        let mut previous: Option<String> = None;
        for _ in 0..count {
            let len = *bytes.get(at).ok_or(CompactError::BadCheckpoint)?;
            at += 1;
            let id_end = at
                .checked_add(usize::from(len))
                .ok_or(CompactError::BadCheckpoint)?;
            let id_bytes = bytes.get(at..id_end).ok_or(CompactError::BadCheckpoint)?;
            at = id_end;
            let id = std::str::from_utf8(id_bytes).map_err(|_| CompactError::BadCheckpoint)?;
            if !valid_id(id) {
                return Err(CompactError::BadCheckpoint);
            }
            if previous.as_deref().is_some_and(|prior| id <= prior) {
                return Err(CompactError::BadCheckpoint);
            }
            let solid = Solid {
                x: read_i32(bytes, &mut at)?,
                y: read_i32(bytes, &mut at)?,
                z: read_i32(bytes, &mut at)?,
                hx: read_i32(bytes, &mut at)?,
                hy: read_i32(bytes, &mut at)?,
                hz: read_i32(bytes, &mut at)?,
            };
            previous = Some(id.to_string());
            objects.insert(id.to_string(), solid);
        }
        if at != bytes.len() {
            return Err(CompactError::BadCheckpoint);
        }
        Ok(Self {
            objects,
            undo: VecDeque::new(),
        })
    }

    /// Apply every act, or restore the scene to the bytes from before the batch.
    ///
    /// An empty batch and a batch longer than [`MAX_ACTS`] fail before any edit and do not
    /// push a checkpoint. A later act that fails decodes the before-bytes, checks the
    /// re-encoded bytes, and returns [`CompactError::RolledBack`].
    pub fn apply_batch(&mut self, acts: &[Act]) -> Result<usize, CompactError> {
        if acts.is_empty() {
            return Err(CompactError::EmptyBatch);
        }
        if acts.len() > MAX_ACTS {
            return Err(CompactError::BatchTooLong);
        }
        let before = self.to_bytes();
        for (index, act) in acts.iter().enumerate() {
            if let Err(cause) = self.apply_one(act) {
                return self.rollback(before, index, cause);
            }
        }
        self.push_undo(before);
        Ok(acts.len())
    }

    /// Pop one checkpoint and replace the objects with the decoded snapshot.
    pub fn undo(&mut self) -> Result<(), CompactError> {
        let Some(bytes) = self.undo.pop_back() else {
            return Err(CompactError::NoCheckpoint);
        };
        match decode_checked(&bytes) {
            Ok(objects) => {
                self.objects = objects;
                Ok(())
            }
            Err(error) => {
                self.undo.push_back(bytes);
                Err(error)
            }
        }
    }

    fn rollback(
        &mut self,
        before: Vec<u8>,
        index: usize,
        cause: CompactError,
    ) -> Result<usize, CompactError> {
        match decode_checked(&before) {
            Ok(objects) => {
                self.objects = objects;
                Err(CompactError::RolledBack {
                    index,
                    cause: Box::new(cause),
                })
            }
            Err(error) => Err(error),
        }
    }

    fn push_undo(&mut self, before: Vec<u8>) {
        if self.undo.len() == MAX_UNDO {
            self.undo.pop_front();
        }
        self.undo.push_back(before);
    }

    fn apply_one(&mut self, act: &Act) -> Result<(), CompactError> {
        match act {
            Act::Spawn {
                id,
                x,
                y,
                z,
                hx,
                hy,
                hz,
            } => {
                if !valid_id(id) {
                    return Err(CompactError::BadId);
                }
                check_extent(*hx)?;
                check_extent(*hy)?;
                check_extent(*hz)?;
                check_placed(*x, *hx)?;
                check_placed(*y, *hy)?;
                check_placed(*z, *hz)?;
                if self.objects.contains_key(id) {
                    return Err(CompactError::DuplicateId { id: id.clone() });
                }
                if self.objects.len() >= MAX_OBJECTS {
                    return Err(CompactError::TooManyObjects);
                }
                self.objects.insert(
                    id.clone(),
                    Solid {
                        x: *x,
                        y: *y,
                        z: *z,
                        hx: *hx,
                        hy: *hy,
                        hz: *hz,
                    },
                );
                Ok(())
            }
            Act::Move { id, x, y, z } => {
                let Some(solid) = self.objects.get(id).copied() else {
                    return Err(CompactError::UnknownObject { id: id.clone() });
                };
                check_placed(*x, solid.hx)?;
                check_placed(*y, solid.hy)?;
                check_placed(*z, solid.hz)?;
                if let Some(stored) = self.objects.get_mut(id) {
                    stored.x = *x;
                    stored.y = *y;
                    stored.z = *z;
                }
                Ok(())
            }
            Act::Remove { id } => {
                if self.objects.remove(id).is_none() {
                    return Err(CompactError::UnknownObject { id: id.clone() });
                }
                Ok(())
            }
        }
    }
}

/// Parse one act object or a `{ "acts": [ ... ] }` batch.
///
/// JSON objects may list keys in any order. Unknown keys fail. The grammar export is what
/// pins key order for a local model.
pub(crate) fn parse_acts(params: &serde_json::Value) -> Result<Vec<Act>, CompactError> {
    let Some(map) = params.as_object() else {
        return Err(CompactError::BadArgs);
    };
    if map.contains_key("acts") {
        if map.len() != 1 {
            return Err(CompactError::UnknownField);
        }
        let items = map
            .get("acts")
            .and_then(serde_json::Value::as_array)
            .ok_or(CompactError::BadArgs)?;
        return items.iter().map(parse_act).collect();
    }
    if map.contains_key("verb") {
        return parse_act(params).map(|act| vec![act]);
    }
    Err(CompactError::BadArgs)
}

pub(crate) fn parse_act(value: &serde_json::Value) -> Result<Act, CompactError> {
    let Some(map) = value.as_object() else {
        return Err(CompactError::BadArgs);
    };
    let verb = map
        .get("verb")
        .and_then(serde_json::Value::as_str)
        .ok_or(CompactError::BadArgs)?;
    match verb {
        "spawn" => {
            allow_only(map, &["verb", "id", "x", "y", "z", "hx", "hy", "hz"])?;
            Ok(Act::Spawn {
                id: need_id(map)?,
                x: need_coord(map, "x")?,
                y: need_coord(map, "y")?,
                z: need_coord(map, "z")?,
                hx: need_extent(map, "hx")?,
                hy: need_extent(map, "hy")?,
                hz: need_extent(map, "hz")?,
            })
        }
        "move" => {
            allow_only(map, &["verb", "id", "x", "y", "z"])?;
            Ok(Act::Move {
                id: need_id(map)?,
                x: need_coord(map, "x")?,
                y: need_coord(map, "y")?,
                z: need_coord(map, "z")?,
            })
        }
        "remove" => {
            allow_only(map, &["verb", "id"])?;
            Ok(Act::Remove { id: need_id(map)? })
        }
        _ => Err(CompactError::UnknownVerb),
    }
}

fn decode_checked(bytes: &[u8]) -> Result<BTreeMap<String, Solid>, CompactError> {
    let restored = CompactWorld::from_bytes(bytes)?;
    if restored.to_bytes() != bytes {
        return Err(CompactError::RestoreMismatch);
    }
    Ok(restored.objects)
}

fn read_i32(bytes: &[u8], at: &mut usize) -> Result<i32, CompactError> {
    let end = at.checked_add(4).ok_or(CompactError::BadCheckpoint)?;
    let slice = bytes.get(*at..end).ok_or(CompactError::BadCheckpoint)?;
    let mut buf = [0u8; 4];
    buf.copy_from_slice(slice);
    *at = end;
    Ok(i32::from_le_bytes(buf))
}

#[doc(hidden)]
pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=16).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

fn allow_only(
    map: &serde_json::Map<String, serde_json::Value>,
    allowed: &[&str],
) -> Result<(), CompactError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        Err(CompactError::UnknownField)
    } else {
        Ok(())
    }
}

fn need_id(map: &serde_json::Map<String, serde_json::Value>) -> Result<String, CompactError> {
    let id = map
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or(CompactError::BadArgs)?;
    if valid_id(id) {
        Ok(id.to_string())
    } else {
        Err(CompactError::BadId)
    }
}

fn need_i32(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<i32, CompactError> {
    let Some(value) = map.get(key) else {
        return Err(CompactError::BadArgs);
    };
    let Some(number) = value.as_i64() else {
        return Err(CompactError::BadNumber);
    };
    i32::try_from(number).map_err(|_| CompactError::BadNumber)
}

fn need_coord(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<i32, CompactError> {
    let number = need_i32(map, key)?;
    if number.unsigned_abs() > u32::try_from(COORD_LIMIT).unwrap_or(u32::MAX) {
        return Err(CompactError::CoordRange);
    }
    Ok(number)
}

fn need_extent(map: &serde_json::Map<String, serde_json::Value>, key: &str) -> Result<i32, CompactError> {
    let number = need_i32(map, key)?;
    check_extent(number)?;
    Ok(number)
}

fn check_extent(extent: i32) -> Result<(), CompactError> {
    if (MIN_EXTENT..=MAX_EXTENT).contains(&extent) {
        Ok(())
    } else {
        Err(CompactError::BadExtent)
    }
}

fn check_placed(center: i32, extent: i32) -> Result<(), CompactError> {
    if center.unsigned_abs() > u32::try_from(COORD_LIMIT).unwrap_or(u32::MAX) {
        return Err(CompactError::CoordRange);
    }
    if center.checked_add(extent).is_none() || center.checked_sub(extent).is_none() {
        return Err(CompactError::CoordRange);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn(id: &str, x: i32, hx: i32) -> Act {
        Act::Spawn {
            id: id.to_string(),
            x,
            y: 0,
            z: 0,
            hx,
            hy: 1,
            hz: 1,
        }
    }

    fn solid_of(world: &CompactWorld, id: &str) -> Option<(i32, i32, i32, i32, i32, i32)> {
        world
            .get(id)
            .map(|solid| (solid.x, solid.y, solid.z, solid.hx, solid.hy, solid.hz))
    }

    #[test]
    fn batch_rollback_leaves_the_world_byte_identical() {
        let mut world = CompactWorld::new();
        assert!(world.apply_batch(&[spawn("a", 0, 1), spawn("b", 5, 1)]).is_ok());
        let before = world.to_bytes();
        let depth = world.undo_depth();
        let failed = world.apply_batch(&[
            spawn("c", 9, 1),
            Act::Remove {
                id: "missing".to_string(),
            },
        ]);
        match failed {
            Err(CompactError::RolledBack { index: 1, cause }) => {
                assert_eq!(cause.code(), "compact_unknown_object");
            }
            Err(error) => panic!("{error}"),
            Ok(applied) => panic!("applied {applied}"),
        }
        assert_eq!(world.to_bytes(), before);
        assert_eq!(world.undo_depth(), depth);
        assert_eq!(solid_of(&world, "a"), Some((0, 0, 0, 1, 1, 1)));
        assert_eq!(solid_of(&world, "b"), Some((5, 0, 0, 1, 1, 1)));
        assert!(world.get("c").is_none());
        match CompactWorld::from_bytes(&before) {
            Ok(decoded) => assert_eq!(decoded.to_bytes(), before),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn snapshot_round_trip_keeps_every_field_and_undo_restores_it() {
        let mut world = CompactWorld::new();
        assert!(
            world
                .apply_batch(&[Act::Spawn {
                    id: "box".to_string(),
                    x: -40,
                    y: 2,
                    z: 3,
                    hx: 4,
                    hy: 5,
                    hz: 6,
                }])
                .is_ok()
        );
        let first = world.to_bytes();
        assert_eq!(
            CompactWorld::from_bytes(&first).map(|decoded| decoded.to_bytes()),
            Ok(first.clone())
        );
        assert!(
            world
                .apply_batch(&[Act::Move {
                    id: "box".to_string(),
                    x: 8,
                    y: 2,
                    z: 3,
                }])
                .is_ok()
        );
        assert_eq!(solid_of(&world, "box"), Some((8, 2, 3, 4, 5, 6)));
        assert!(world.undo().is_ok());
        assert_eq!(world.to_bytes(), first);
        assert_eq!(solid_of(&world, "box"), Some((-40, 2, 3, 4, 5, 6)));
        assert!(world.undo().is_ok());
        assert!(world.is_empty());
        assert_eq!(world.undo(), Err(CompactError::NoCheckpoint));
    }

    #[test]
    fn a_failed_batch_does_not_push_a_checkpoint_and_two_undos_step_back() {
        let mut world = CompactWorld::new();
        assert!(world.apply_batch(&[spawn("a", 0, 1)]).is_ok());
        let middle = world.to_bytes();
        assert!(world.apply_batch(&[spawn("b", 4, 2)]).is_ok());
        assert!(world.apply_batch(&[spawn("a", 1, 1)]).is_err());
        assert_eq!(world.undo_depth(), 2);
        assert!(world.get("b").is_some());
        assert!(world.undo().is_ok());
        assert_eq!(world.to_bytes(), middle);
        assert!(world.get("b").is_none());
    }

    #[test]
    fn empty_batch_and_bad_snapshots_do_not_change_objects() {
        let mut world = CompactWorld::new();
        assert_eq!(world.apply_batch(&[]), Err(CompactError::EmptyBatch));
        assert_eq!(world.undo_depth(), 0);
        assert!(CompactWorld::from_bytes(b"CSW0").is_err());
        assert!(CompactWorld::from_bytes(b"CSW1\x00\x00\x00\x00extra").is_err());
        let mut bytes = world.to_bytes();
        bytes.push(1);
        assert!(CompactWorld::from_bytes(&bytes).is_err());
    }

    #[test]
    fn duplicate_id_inside_one_batch_rolls_back_the_spawn() {
        let mut world = CompactWorld::new();
        let before = world.to_bytes();
        let failed = world.apply_batch(&[spawn("a", 0, 1), spawn("a", 2, 1)]);
        assert!(matches!(failed, Err(CompactError::RolledBack { index: 1, .. })));
        assert_eq!(world.to_bytes(), before);
        assert!(world.is_empty());
    }
}
