// SPDX-License-Identifier: MPL-2.0
//! Chunk bitmap. On disk: magic `RGHB`, version 1, chunk count, then one bit per chunk.

use crate::error::HandoffError;

/// Largest chunk count a manifest may declare.
pub(crate) const MAX_CHUNKS: u32 = 1_048_576;

const MAGIC: &[u8; 4] = b"RGHB";
const VERSION: u32 = 1;

/// Which chunk indexes have been committed.
#[derive(Debug, Clone)]
pub(crate) struct Bits {
    count: u32,
    set_count: u32,
    bytes: Vec<u8>,
}

impl Bits {
    /// An empty bitmap for `count` chunks.
    pub(crate) fn new(count: u32) -> Result<Self, HandoffError> {
        if count > MAX_CHUNKS {
            return Err(HandoffError::BadManifest("too many chunks".to_string()));
        }
        let n = usize::try_from(count).map_err(|_| HandoffError::BadManifest("chunks".to_string()))?;
        Ok(Self {
            count,
            set_count: 0,
            bytes: vec![0u8; n.div_ceil(8)],
        })
    }

    /// `true` when chunk `index` is marked committed.
    pub(crate) fn get(&self, index: u32) -> bool {
        let Ok(i) = usize::try_from(index) else {
            return false;
        };
        if index >= self.count {
            return false;
        }
        let Some(byte) = self.bytes.get(i / 8).copied() else {
            return false;
        };
        byte & (1u8 << (i & 7)) != 0
    }

    /// Mark chunk `index` committed. Returns whether the bit changed.
    pub(crate) fn set(&mut self, index: u32) -> bool {
        let Ok(i) = usize::try_from(index) else {
            return false;
        };
        if index >= self.count || self.get(index) {
            return false;
        }
        if let Some(byte) = self.bytes.get_mut(i / 8) {
            *byte |= 1u8 << (i & 7);
            self.set_count = self.set_count.saturating_add(1);
            return true;
        }
        false
    }

    /// Every chunk index is marked committed. Vacuously true when there are no chunks.
    pub(crate) fn all_set(&self) -> bool {
        self.set_count == self.count
    }

    /// Chunk `index` is the only one that is not marked.
    pub(crate) fn only_missing(&self, index: u32) -> bool {
        index < self.count && !self.get(index) && self.set_count.saturating_add(1) == self.count
    }

    /// How many chunk indexes this bitmap covers.
    pub(crate) fn count(&self) -> u32 {
        self.count
    }

    /// Length of [`Self::encode`] for `count` chunks.
    pub(crate) fn encoded_len(count: u32) -> usize {
        usize::try_from(count).map_or(usize::MAX, |n| n.div_ceil(8).saturating_add(12))
    }

    /// Encode the on-disk form.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.bytes.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out.extend_from_slice(&self.bytes);
        out
    }

    /// Decode a bitmap. `None` when the magic, version, or chunk count does not match.
    pub(crate) fn decode(data: &[u8], count: u32) -> Option<Self> {
        if data.len() < 12 || data[..4] != MAGIC[..] {
            return None;
        }
        let version = u32::from_le_bytes(data[4..8].try_into().ok()?);
        let stored = u32::from_le_bytes(data[8..12].try_into().ok()?);
        if version != VERSION || stored != count {
            return None;
        }
        let mut bits = Self::new(count).ok()?;
        if data.len() != 12 + bits.bytes.len() {
            return None;
        }
        bits.bytes.copy_from_slice(&data[12..]);
        let marked = (0..count).filter(|index| bits.get(*index)).count();
        bits.set_count = u32::try_from(marked).unwrap_or(0);
        Some(bits)
    }
}
