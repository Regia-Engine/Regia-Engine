// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/read/{headers,tree}.rs
// (https://github.com/Algebraic-UG/alembic_rust). Copyright (c) 2026 Algebraic UG. Changed for Regia Engine.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Decodes header records: objects, properties, the metadata dictionary and time samplings.

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::format::{
    DataType, HIERARCHY_HASHES_LEN, INLINE_METADATA, NO_METADATA, Pod, property_bits as bits,
};
use crate::metadata::MetaData;
use crate::time::TimeSampling;

/// The width code of 4-byte fields.
const WIDE: u32 = 2;

/// The metadata texts headers refer to by index. Entry 0 is the empty metadata.
pub(crate) struct Dictionary(Vec<Arc<MetaData>>);

pub(crate) struct ObjectHeader {
    pub(crate) name: String,
    pub(crate) metadata: Arc<MetaData>,
}

pub(crate) struct PropertyHeader {
    pub(crate) name: String,
    pub(crate) metadata: Arc<MetaData>,
    /// `None` for a compound property.
    pub(crate) samples: Option<SampleHeader>,
}

/// How the samples of a scalar or array property are stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SampleHeader {
    pub(crate) data_type: DataType,
    pub(crate) array: bool,
    pub(crate) count: u32,
    /// The samples from `.0` to `.1` are stored after sample 0. `None` if all samples equal sample 0.
    changed: Option<(u32, u32)>,
    pub(crate) time_sampling: u32,
}

impl SampleHeader {
    /// Which stored sample holds the value of `sample`.
    pub(crate) fn stored_index(&self, sample: u32) -> u32 {
        match self.changed {
            Some((first, last)) if sample >= first => sample.min(last) - first + 1,
            _ => 0,
        }
    }
}

impl Dictionary {
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let mut entries = vec![Arc::new(MetaData::new())];
        let mut fields = Fields(bytes);
        while !fields.0.is_empty() {
            let len = fields.byte()?;
            entries.push(Arc::new(MetaData::deserialize(&fields.text(u32::from(len))?)));
        }
        Ok(Dictionary(entries))
    }

    /// Resolves a metadata index; the text of an inline entry follows in `fields` with a length of `width`.
    fn resolve(&self, index: u8, fields: &mut Fields<'_>, width: u32) -> Result<Arc<MetaData>> {
        if index == INLINE_METADATA {
            let len = fields.sized(width)?;
            return Ok(Arc::new(MetaData::deserialize(&fields.text(len)?)));
        }
        self.0
            .get(usize::from(index))
            .cloned()
            .ok_or(Error::Corrupt("a header refers to metadata that does not exist"))
    }

    pub(crate) fn empty(&self) -> Arc<MetaData> {
        Arc::clone(&self.0[usize::from(NO_METADATA)])
    }
}

/// The headers of an object's children. Two digests follow them in the record.
pub(crate) fn decode_object_headers(bytes: &[u8], dictionary: &Dictionary) -> Result<Vec<ObjectHeader>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let len = bytes
        .len()
        .checked_sub(HIERARCHY_HASHES_LEN)
        .ok_or(Error::Corrupt("a list of child objects is too short"))?;
    let mut fields = Fields(&bytes[..len]);
    let mut headers = Vec::new();
    while !fields.0.is_empty() {
        let name_len = fields.sized(WIDE)?;
        let name = fields.text(name_len)?;
        let index = fields.byte()?;
        let metadata = dictionary.resolve(index, &mut fields, WIDE)?;
        headers.push(ObjectHeader { name, metadata });
    }
    Ok(headers)
}

pub(crate) fn decode_property_headers(bytes: &[u8], dictionary: &Dictionary) -> Result<Vec<PropertyHeader>> {
    let mut fields = Fields(bytes);
    let mut headers = Vec::new();
    while !fields.0.is_empty() {
        let info = fields.sized(WIDE)?;
        let width = info >> bits::WIDTH_SHIFT & 0b11;
        if width > WIDE {
            return Err(Error::Corrupt("a property header has an unknown field width"));
        }
        let samples = match info & bits::KIND_MASK {
            bits::COMPOUND => None,
            kind => Some(decode_samples(info, kind != bits::SCALAR, width, &mut fields)?),
        };
        let name_len = fields.sized(width)?;
        let name = fields.text(name_len)?;
        let index = (info >> bits::METADATA_SHIFT) as u8;
        let metadata = dictionary.resolve(index, &mut fields, width)?;
        headers.push(PropertyHeader {
            name,
            metadata,
            samples,
        });
    }
    Ok(headers)
}

fn decode_samples(info: u32, array: bool, width: u32, fields: &mut Fields<'_>) -> Result<SampleHeader> {
    let pod = Pod::from_code(info >> bits::POD_SHIFT & 0xf)
        .ok_or(Error::Corrupt("a property has an unknown component type"))?;
    let data_type = DataType::new(pod, (info >> bits::EXTENT_SHIFT) as u8);
    let count = fields.sized(width)?;
    let changed = if info & bits::HAS_CHANGED_RANGE != 0 {
        let (first, last) = (fields.sized(width)?, fields.sized(width)?);
        if first > last || last >= count.max(1) {
            return Err(Error::Corrupt(
                "a property has an invalid range of changed samples",
            ));
        }
        // The range 0 to 0 says that nothing changes.
        (first > 0).then_some((first, last))
    } else if info & bits::CONSTANT != 0 || count < 2 {
        None
    } else {
        Some((1, count - 1))
    };
    let time_sampling = if info & bits::HAS_TIME_SAMPLING != 0 {
        fields.sized(width)?
    } else {
        0
    };
    Ok(SampleHeader {
        data_type,
        array,
        count,
        changed,
        time_sampling,
    })
}

pub(crate) fn decode_time_samplings(bytes: &[u8]) -> Result<Vec<TimeSampling>> {
    let mut fields = Fields(bytes);
    let mut samplings = Vec::new();
    while !fields.0.is_empty() {
        let _max_samples = fields.sized(WIDE)?;
        let period = fields.double()?;
        let count = fields.sized(WIDE)? as usize;
        let times = fields.take(count.saturating_mul(size_of::<f64>()))?;
        let times = times.as_chunks().0.iter().map(|&time| f64::from_le_bytes(time));
        samplings.push(TimeSampling::from_file(period, times.collect())?);
    }
    Ok(samplings)
}

/// The bytes of a record that are not decoded yet.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (taken, rest) = self
            .0
            .split_at_checked(len)
            .ok_or(Error::Corrupt("a header record ends inside a header"))?;
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// An unsigned number of `1 << width` bytes.
    fn sized(&mut self, width: u32) -> Result<u32> {
        let bytes = self.take(1 << width)?;
        Ok(bytes
            .iter()
            .rev()
            .fold(0, |value, &byte| value << 8 | u32::from(byte)))
    }

    fn double(&mut self) -> Result<f64> {
        let mut bytes = [0; 8];
        bytes.copy_from_slice(self.take(8)?);
        Ok(f64::from_le_bytes(bytes))
    }

    fn text(&mut self, len: u32) -> Result<String> {
        Ok(String::from_utf8_lossy(self.take(len as usize)?).into_owned())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn samples(count: u32, changed: Option<(u32, u32)>) -> SampleHeader {
        SampleHeader {
            data_type: DataType::new(Pod::Int32, 1),
            array: true,
            count,
            changed,
            time_sampling: 0,
        }
    }

    #[test]
    fn stored_index_skips_repeats_at_both_ends() {
        let stored = |header: SampleHeader| -> Vec<u32> {
            (0..header.count)
                .map(|sample| header.stored_index(sample))
                .collect()
        };
        assert_eq!(stored(samples(4, None)), [0, 0, 0, 0]);
        assert_eq!(stored(samples(4, Some((1, 3)))), [0, 1, 2, 3]);
        assert_eq!(stored(samples(7, Some((2, 4)))), [0, 0, 1, 2, 3, 3, 3]);
    }

    #[test]
    fn damaged_headers_are_errors() {
        let dictionary = Dictionary::decode(b"\x03k=a").unwrap();
        assert!(Dictionary::decode(b"\x04k=a").is_err());
        assert!(decode_object_headers(&[0; 31], &dictionary).is_err());
        assert!(decode_object_headers(&[0; 32], &dictionary).unwrap().is_empty());
        let property = |info: u32, fields: &[u8]| {
            decode_property_headers(&[&info.to_le_bytes(), fields].concat(), &dictionary)
                .map(|headers| headers.len())
        };
        assert_eq!(property(1 << 20, b"\x01c").unwrap(), 1);
        assert!(property(2 << 20, b"\x01c").is_err());
        assert!(property(3 << 2, b"\x01c").is_err());
        assert!(property(0, b"\x02c").is_err());
        assert!(property(2 | 15 << 4, b"\x01\x01c").is_err());
        assert_eq!(property(2 | 1 << 9, b"\x05\x02\x03\x01c").unwrap(), 1);
        assert!(property(2 | 1 << 9, b"\x05\x03\x02\x01c").is_err());
        assert!(property(2 | 1 << 9, b"\x05\x03\x05\x01c").is_err());
        assert!(decode_time_samplings(&[0xff; 16]).is_err());
    }
}
