// SPDX-License-Identifier: MPL-2.0
//! The op log `VXOL` v1 (spec 122 § 7.1) and `replay` (§ 7.2).

use std::num::NonZeroUsize;

use crate::{CsgMode, Material, Op, OpError, OpReport, Shape, VoxelField};

/// Magic of an op log.
const MAGIC: [u8; 4] = *b"VXOL";
/// The op-log version this crate writes and the newest it reads.
pub const OPLOG_VERSION: u32 = 1;
/// Header bytes: magic, version, count.
const HEADER_BYTES: usize = 12;
/// Bytes per record.
const RECORD_BYTES: usize = 32;

/// An ordered list of ops (spec 122 § 7): tests, tools, replays. Not part of the field's state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpLog {
    ops: Vec<Op>,
}

/// Op-log decode errors (agent codes in parentheses).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpLogError {
    /// (`oplog_newer_version`) written by a newer version than [`OPLOG_VERSION`].
    #[error("op log version {0} is newer than {OPLOG_VERSION}")]
    NewerVersion(u32),
    /// (`oplog_bad_op`) a record with an unknown mode or shape, a non-zero reserved or padding field, or an op that
    /// fails spec 122 § 6.4.
    #[error("op {index} is not a valid op")]
    BadOp {
        /// The record's index.
        index: u32,
    },
    /// (`oplog_corrupt`) a bad magic or version, a length that disagrees with the count, or trailing bytes.
    #[error("op log corrupt at byte {offset}")]
    Corrupt {
        /// The first byte that does not fit.
        offset: u64,
    },
}

impl OpLogError {
    /// The agent error code.
    pub fn code(&self) -> &'static str {
        match self {
            OpLogError::NewerVersion(_) => "oplog_newer_version",
            OpLogError::BadOp { .. } => "oplog_bad_op",
            OpLogError::Corrupt { .. } => "oplog_corrupt",
        }
    }
}

/// A replay that stopped at a failing op.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("op {index} failed: {error}")]
pub struct ReplayError {
    /// The failing op's index in the log.
    pub index: u32,
    /// Why it failed.
    pub error: OpError,
}

impl ReplayError {
    /// The agent error code (the op's).
    pub fn code(&self) -> &'static str {
        self.error.code()
    }
}

fn record(op: &Op) -> [u8; RECORD_BYTES] {
    let (mode, material) = match op.mode {
        CsgMode::Carve => (0u8, 0u8),
        CsgMode::Fill(m) => (1, m.0),
        CsgMode::Paint(m) => (2, m.0),
    };
    let (shape, words): (u8, [i32; 7]) = match op.shape {
        Shape::Sphere {
            center_mm: c,
            radius_mm: r,
        } => (0, [c[0], c[1], c[2], r, 0, 0, 0]),
        Shape::Capsule {
            a_mm: a,
            b_mm: b,
            radius_mm: r,
        } => (1, [a[0], a[1], a[2], b[0], b[1], b[2], r]),
        Shape::Box {
            min_mm: lo,
            max_mm: hi,
        } => (2, [lo[0], lo[1], lo[2], hi[0], hi[1], hi[2], 0]),
    };
    let mut out = [0u8; RECORD_BYTES];
    out[0] = mode;
    out[1] = material;
    out[2] = shape;
    for (slot, word) in out[4..].as_chunks_mut::<4>().0.iter_mut().zip(words) {
        *slot = word.to_le_bytes();
    }
    out
}

fn parse_record(bytes: &[u8; RECORD_BYTES]) -> Option<Op> {
    let w: Vec<i32> = bytes[4..]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| i32::from_le_bytes(*c))
        .collect();
    if bytes[3] != 0 {
        return None;
    }
    let mode = match (bytes[0], bytes[1]) {
        (0, 0) => CsgMode::Carve,
        (1, m) => CsgMode::Fill(Material(m)),
        (2, m) => CsgMode::Paint(Material(m)),
        _ => return None,
    };
    let shape = match bytes[2] {
        0 if w[4..].iter().all(|&x| x == 0) => Shape::Sphere {
            center_mm: [w[0], w[1], w[2]],
            radius_mm: w[3],
        },
        1 => Shape::Capsule {
            a_mm: [w[0], w[1], w[2]],
            b_mm: [w[3], w[4], w[5]],
            radius_mm: w[6],
        },
        2 if w[6] == 0 => Shape::Box {
            min_mm: [w[0], w[1], w[2]],
            max_mm: [w[3], w[4], w[5]],
        },
        _ => return None,
    };
    let op = Op { mode, shape };
    op.validate().ok().map(|()| op)
}

impl OpLog {
    /// An empty log.
    pub fn new() -> OpLog {
        OpLog::default()
    }

    /// Appends one op.
    pub fn push(&mut self, op: Op) {
        self.ops.push(op);
    }

    /// The ops in order.
    pub fn ops(&self) -> &[Op] {
        &self.ops
    }

    /// Appends the byte-stable encoding (spec 122 § 7.1): `VXOL`, version 1, the count, then 32 bytes per op.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.reserve(HEADER_BYTES + RECORD_BYTES * self.ops.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&OPLOG_VERSION.to_le_bytes());
        // A log longer than u32::MAX ops cannot be encoded; the count saturates and decode refuses the length.
        out.extend_from_slice(&u32::try_from(self.ops.len()).unwrap_or(u32::MAX).to_le_bytes());
        for op in &self.ops {
            out.extend_from_slice(&record(op));
        }
    }

    /// Reads an encoding; refuses a newer version, a bad record or trailing bytes. Allocates at most what the
    /// input's length allows.
    pub fn decode(bytes: &[u8]) -> Result<OpLog, OpLogError> {
        let corrupt = |offset: usize| OpLogError::Corrupt {
            offset: offset as u64,
        };
        let Some((header, body)) = bytes.split_first_chunk::<HEADER_BYTES>() else {
            return Err(corrupt(bytes.len().min(4)));
        };
        if header[0..4] != MAGIC {
            return Err(corrupt(0));
        }
        let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
        if version > OPLOG_VERSION {
            return Err(OpLogError::NewerVersion(version));
        }
        if version == 0 {
            return Err(corrupt(4));
        }
        let count = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
        let (records, tail) = body.as_chunks::<RECORD_BYTES>();
        let whole = records.len();
        if (count as usize) > whole {
            return Err(corrupt(HEADER_BYTES + whole * RECORD_BYTES));
        }
        if (count as usize) < whole || !tail.is_empty() {
            return Err(corrupt(HEADER_BYTES + count as usize * RECORD_BYTES));
        }
        let mut ops = Vec::with_capacity(whole);
        for (index, rec) in records.iter().enumerate() {
            match parse_record(rec) {
                Some(op) => ops.push(op),
                // index < count, a u32.
                None => return Err(OpLogError::BadOp { index: index as u32 }),
            }
        }
        Ok(OpLog { ops })
    }
}

impl FromIterator<Op> for OpLog {
    fn from_iter<I: IntoIterator<Item = Op>>(iter: I) -> OpLog {
        OpLog {
            ops: iter.into_iter().collect(),
        }
    }
}

/// Applies `log` to a clone of `base` in order and returns the result. Stops at the first op that fails and names
/// its index. The result is identical for every `threads` value (spec 122 § 9).
pub fn replay(base: &VoxelField, log: &OpLog, threads: NonZeroUsize) -> Result<VoxelField, ReplayError> {
    let mut field = base.clone();
    let mut report = OpReport::default();
    for (index, op) in log.ops.iter().enumerate() {
        field
            .apply_threads(op, threads, &mut report)
            .map_err(|error| ReplayError {
                index: u32::try_from(index).unwrap_or(u32::MAX),
                error,
            })?;
    }
    Ok(field)
}
