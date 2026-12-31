// SPDX-License-Identifier: MPL-2.0
//! The `.voxfield` file, version 1 (spec 122 § 13, `docs/formats/voxel-field.md`).
//!
//! A 64-byte header, then the canonical body [`VoxelField::field_hash`] hashes, all little-endian. Equal fields give
//! equal files. [`VoxelField::decode`] accepts only the bytes [`VoxelField::encode`] writes: every reserved byte,
//! every slot pair and every dense voxel is checked, and no allocation is made before the bytes behind it are known
//! to be there.

use std::sync::Arc;

use crate::field::{Slot, uniform_slot, validate_volumes};
use crate::hash::{TAG_AIR, TAG_DENSE, TAG_SOLID, VOLUME_ROW_BYTES};
use crate::{
    BRICK_EDGE, BRICK_VOXELS, DIST_CLAMP, DIST_ONE, DenseBrick, MAX_VOLUMES, Material, VolumeId, VolumeSpec,
    Voxel, VoxelField,
};

/// Magic of a `.voxfield` file.
const MAGIC: [u8; 4] = *b"VXFD";
/// The format's name in `docs/formats/`.
pub const VOXFIELD_FORMAT: &str = "voxel-field";
/// The `.voxfield` version this crate writes and the newest it reads.
pub const VOXFIELD_VERSION: u32 = 1;

/// Header bytes.
const HEADER_BYTES: usize = 64;
const VERSION_AT: usize = 4;
const FLAGS_AT: usize = 8;
const EDGE_AT: usize = 12;
const ONE_AT: usize = 16;
const CLAMP_AT: usize = 20;
const COUNT_AT: usize = 24;
const HASH_AT: usize = 28;
const RESERVED_AT: usize = 60;
/// Bytes of one slot in the file.
const SLOT_PAIR_BYTES: usize = 2;
/// Bytes of a dense brick's distances, then of the whole brick.
const BRICK_DIST_BYTES: usize = 2 * BRICK_VOXELS;
const BRICK_BYTES: usize = 3 * BRICK_VOXELS;

/// The migration from each older version to the next: entry `v - 1` turns a decoded version-`v` field into version
/// `v + 1`'s. Empty at version 1.
const MIGRATIONS: [fn(VoxelField) -> VoxelField; VOXFIELD_VERSION as usize - 1] = [];

/// `.voxfield` decode errors (agent codes in parentheses).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VoxfieldError {
    /// (`voxfield_bad_magic`) the file does not start with `VXFD`.
    #[error("not a voxel field file")]
    BadMagic,
    /// (`voxfield_newer_version`) written by a newer version than [`VOXFIELD_VERSION`].
    #[error("voxel field version {0} is newer than {VOXFIELD_VERSION}")]
    NewerVersion(u32),
    /// (`voxfield_corrupt`) a value the format does not allow, a voxel or brick that is not in canonical form, a
    /// length that disagrees with the counts, or trailing bytes.
    #[error("voxel field corrupt at byte {offset}")]
    Corrupt {
        /// The first byte that does not fit; the file's length when bytes are missing.
        offset: u64,
    },
    /// (`voxfield_hash_mismatch`) the body is well formed but is not the one the header's hash was taken from.
    #[error("the voxel field's body does not match its hash")]
    HashMismatch,
}

impl VoxfieldError {
    /// The agent error code.
    pub fn code(&self) -> &'static str {
        match self {
            VoxfieldError::BadMagic => "voxfield_bad_magic",
            VoxfieldError::NewerVersion(_) => "voxfield_newer_version",
            VoxfieldError::Corrupt { .. } => "voxfield_corrupt",
            VoxfieldError::HashMismatch => "voxfield_hash_mismatch",
        }
    }
}

/// The ordered v1 layout: the text the format gate hashes, so a layout change without a version bump is caught.
/// Every field appears in file order with its type.
pub fn voxfield_schema_fingerprint() -> String {
    format!(
        "header {HEADER_BYTES}: magic [u8;4]=VXFD, format_version u32, flags u32=0, brick_edge u32={BRICK_EDGE}, \
         dist_one u32={DIST_ONE}, dist_clamp u32={DIST_CLAMP}, volume_count u32<={MAX_VOLUMES}, body_hash \
         [u8;32]=blake3(body), reserved u32=0; volume {VOLUME_ROW_BYTES}: id u16 ascending, rim u8, below u8, above u8, \
         reserved [u8;3]=0, voxel_mm u32, origin_mm [i32;3], bricks [u16;3], reserved [u8;2]=0; slot \
         {SLOT_PAIR_BYTES} per brick, x then y then z: tag u8 (air={TAG_AIR}, solid={TAG_SOLID}, dense={TAG_DENSE}), \
         material u8; dense brick {BRICK_BYTES} in slot order: dist [i16;{BRICK_VOXELS}], material \
         [u8;{BRICK_VOXELS}]; little-endian; canonical: material 0 iff dist>=0, |dist|<=dist_clamp, no dense brick \
         that is air or one solid"
    )
}

/// The `from` version of every registered migration step, oldest first (none at version 1).
pub fn voxfield_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// `voxfield_corrupt` at a byte offset.
fn corrupt(offset: usize) -> VoxfieldError {
    VoxfieldError::Corrupt {
        offset: offset as u64,
    }
}

/// The `N` bytes at `at`, or `voxfield_corrupt` at the end of the input.
fn array<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], VoxfieldError> {
    bytes
        .get(at..)
        .and_then(|rest| rest.first_chunk::<N>())
        .copied()
        .ok_or_else(|| corrupt(bytes.len()))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, VoxfieldError> {
    array(bytes, at).map(u32::from_le_bytes)
}

/// The next `len` bytes at `*at`, which moves past them, or `voxfield_corrupt` at the end of the input. `len` is a
/// `u64` so a claimed size never wraps on a 32-bit target.
fn take<'a>(bytes: &'a [u8], at: &mut usize, len: u64) -> Result<&'a [u8], VoxfieldError> {
    let rest = &bytes[*at..];
    match usize::try_from(len).ok().and_then(|len| rest.get(..len)) {
        Some(part) => {
            *at += part.len();
            Ok(part)
        }
        None => Err(corrupt(bytes.len())),
    }
}

impl VoxelField {
    /// Appends the `.voxfield` bytes (spec 122 § 13.1): the header, then the canonical body. Equal voxel values give
    /// equal bytes, and the header's `body_hash` is [`VoxelField::field_hash`].
    pub fn encode(&self, out: &mut Vec<u8>) {
        let start = out.len();
        let mut header = [0u8; HEADER_BYTES];
        header[..VERSION_AT].copy_from_slice(&MAGIC);
        for (at, value) in [
            (VERSION_AT, VOXFIELD_VERSION),
            (EDGE_AT, BRICK_EDGE),
            (ONE_AT, DIST_ONE as u32),
            (CLAMP_AT, u32::from(DIST_CLAMP.unsigned_abs())),
            (COUNT_AT, self.specs.len() as u32),
        ] {
            header[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&header);
        self.write_body(&mut |bytes| out.extend_from_slice(bytes));
        let hash = blake3::hash(&out[start + HEADER_BYTES..]);
        out[start + HASH_AT..start + RESERVED_AT].copy_from_slice(hash.as_bytes());
    }

    /// Reads a `.voxfield` file of any version up to [`VOXFIELD_VERSION`]. The field's state term is 0.
    ///
    /// Refuses everything [`VoxelField::encode`] would not write, so `encode` of the result gives the same bytes for
    /// a file of the current version. The version is read before the rest of the header, whose length another
    /// version may change. Counts are checked against the bytes left before memory is taken for them, so the
    /// allocation stays within a small multiple of the input's length. Never panics.
    pub fn decode(bytes: &[u8]) -> Result<VoxelField, VoxfieldError> {
        if bytes.len() < MAGIC.len() && MAGIC.starts_with(bytes) {
            return Err(corrupt(bytes.len()));
        }
        if !bytes.starts_with(&MAGIC) {
            return Err(VoxfieldError::BadMagic);
        }
        let version = u32_at(bytes, VERSION_AT)?;
        let field = match version {
            0 => return Err(corrupt(VERSION_AT)),
            1 => decode_v1(bytes)?,
            newer => return Err(VoxfieldError::NewerVersion(newer)),
        };
        Ok(MIGRATIONS
            .iter()
            .skip(version as usize - 1)
            .fold(field, |field, migrate| migrate(field)))
    }
}

fn decode_v1(bytes: &[u8]) -> Result<VoxelField, VoxfieldError> {
    if bytes.len() < HEADER_BYTES {
        return Err(corrupt(bytes.len()));
    }
    for (at, value) in [
        (FLAGS_AT, 0),
        (EDGE_AT, BRICK_EDGE),
        (ONE_AT, DIST_ONE as u32),
        (CLAMP_AT, u32::from(DIST_CLAMP.unsigned_abs())),
        (RESERVED_AT, 0),
    ] {
        if u32_at(bytes, at)? != value {
            return Err(corrupt(at));
        }
    }
    let count = u32_at(bytes, COUNT_AT)?;
    if count > MAX_VOLUMES as u32 {
        return Err(corrupt(COUNT_AT));
    }

    let mut at = HEADER_BYTES;
    let rows = take(bytes, &mut at, u64::from(count) * VOLUME_ROW_BYTES as u64)?;
    let mut specs = Vec::with_capacity(count as usize);
    for (i, row) in rows.as_chunks::<VOLUME_ROW_BYTES>().0.iter().enumerate() {
        specs.push(volume_row(row).map_err(|byte| corrupt(HEADER_BYTES + i * VOLUME_ROW_BYTES + byte))?);
    }
    validate_volumes(&specs).map_err(|(i, _)| corrupt(HEADER_BYTES + i * VOLUME_ROW_BYTES))?;

    // Validated volumes have at most 2^21 bricks each, so the sum stays far inside u64.
    let bricks = |spec: &VolumeSpec| spec.bricks.iter().map(|&b| u64::from(b)).product::<u64>();
    let table_at = at;
    let table = take(
        bytes,
        &mut at,
        specs.iter().map(bricks).sum::<u64>() * SLOT_PAIR_BYTES as u64,
    )?;
    let pairs = table.as_chunks::<SLOT_PAIR_BYTES>().0;
    let mut dense = 0u32;
    for (i, &[tag, material]) in pairs.iter().enumerate() {
        match (tag, material) {
            (TAG_AIR, 0) | (TAG_SOLID, 1..) => {}
            (TAG_DENSE, 0) => dense += 1,
            _ => return Err(corrupt(table_at + i * SLOT_PAIR_BYTES)),
        }
    }
    let bricks_at = at;
    let brick_bytes = take(bytes, &mut at, u64::from(dense) * BRICK_BYTES as u64)?;
    if at != bytes.len() {
        return Err(corrupt(at));
    }

    let mut pool = Vec::with_capacity(dense as usize);
    for (i, raw) in brick_bytes.as_chunks::<BRICK_BYTES>().0.iter().enumerate() {
        let brick = dense_brick(raw).map_err(|byte| corrupt(bricks_at + i * BRICK_BYTES + byte))?;
        pool.push(Some(Arc::new(brick)));
    }
    if blake3::hash(&bytes[HEADER_BYTES..]).as_bytes()[..] != bytes[HASH_AT..RESERVED_AT] {
        return Err(VoxfieldError::HashMismatch);
    }

    // The dense bricks sit in slot order, so the pool position is a running count.
    let mut next = 0u32;
    let mut pairs = pairs.iter();
    let slots = specs
        .iter()
        .map(|spec| {
            pairs
                .by_ref()
                .take(bricks(spec) as usize)
                .map(|&[tag, material]| {
                    match tag {
                        TAG_SOLID => Slot::Solid(Material(material)),
                        TAG_DENSE => {
                            next += 1;
                            Slot::Dense(next - 1)
                        }
                        _ => Slot::Air,
                    }
                    .pack()
                })
                .collect()
        })
        .collect();
    Ok(VoxelField {
        specs,
        slots,
        pool,
        free: Vec::new(),
        acc: 0,
    })
}

/// One volume row, or the offset in the row of a reserved byte that is not 0. The values are not validated here.
fn volume_row(row: &[u8; VOLUME_ROW_BYTES]) -> Result<VolumeSpec, usize> {
    if let Some(at) = [5, 6, 7, 30, 31].into_iter().find(|&at| row[at] != 0) {
        return Err(at);
    }
    let word = |at: usize| [row[at], row[at + 1], row[at + 2], row[at + 3]];
    let half = |at: usize| u16::from_le_bytes([row[at], row[at + 1]]);
    Ok(VolumeSpec {
        id: VolumeId(half(0)),
        rim: row[2],
        below: Material(row[3]),
        above: Material(row[4]),
        voxel_mm: u32::from_le_bytes(word(8)),
        origin_mm: [12, 16, 20].map(|at| i32::from_le_bytes(word(at))),
        bricks: [24, 26, 28].map(half),
    })
}

/// One dense brick, or the offset in it of the first voxel that is not canonical (its distance), or 0 when the whole
/// brick is uniform air or one solid and so belongs in the slot table.
fn dense_brick(raw: &[u8; BRICK_BYTES]) -> Result<DenseBrick, usize> {
    let (dist, material) = raw.split_at(BRICK_DIST_BYTES);
    let mut brick = DenseBrick::uniform(Voxel::AIR);
    for (i, (d, &m)) in dist.as_chunks::<2>().0.iter().zip(material).enumerate() {
        let voxel = Voxel {
            dist: i16::from_le_bytes(*d),
            material: Material(m),
        };
        if !voxel.is_canonical() {
            return Err(2 * i);
        }
        brick.dist[i] = voxel.dist;
        brick.material[i] = voxel.material;
    }
    if uniform_slot(&brick).is_some() {
        return Err(0);
    }
    Ok(brick)
}
