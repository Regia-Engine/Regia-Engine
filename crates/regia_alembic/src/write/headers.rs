// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/write/{headers,metadata_dictionary}.rs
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
//! Encodes object and property headers and the metadata dictionary they refer to.

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::format::{DataType, INLINE_METADATA, NO_METADATA, property_bits as bits};
use crate::metadata::MetaData;

/// Metadata texts used more than once, stored once per archive and named by a one-byte index.
#[derive(Default)]
pub(crate) struct Dictionary {
    index_by_text: HashMap<String, u8>,
    /// The dictionary record: a length byte and the text, per entry.
    pub(crate) encoded: Vec<u8>,
}

/// Where a header says its metadata is.
struct MetaDataRef {
    index: u8,
    /// Written after the header when the index is [`INLINE_METADATA`].
    inline: Option<String>,
}

impl Dictionary {
    /// Entries are numbered from 1 to 254; 0 and 255 have other meanings.
    fn refer(&mut self, metadata: &MetaData) -> MetaDataRef {
        let text = metadata.serialize();
        if text.is_empty() {
            return MetaDataRef {
                index: NO_METADATA,
                inline: None,
            };
        }
        if let Some(&index) = self.index_by_text.get(&text) {
            return MetaDataRef { index, inline: None };
        }
        let next = self.index_by_text.len() + 1;
        match (u8::try_from(next), u8::try_from(text.len())) {
            (Ok(index), Ok(len)) if index < INLINE_METADATA => {
                self.encoded.push(len);
                self.encoded.extend_from_slice(text.as_bytes());
                self.index_by_text.insert(text, index);
                MetaDataRef { index, inline: None }
            }
            _ => MetaDataRef {
                index: INLINE_METADATA,
                inline: Some(text),
            },
        }
    }
}

fn length(text: &str) -> Result<u32> {
    u32::try_from(text.len()).map_err(|_| Error::TooLarge {
        what: "a name or metadata text",
    })
}

/// Appends the header of an object to the header record of its parent.
pub(crate) fn encode_object_header(
    into: &mut Vec<u8>,
    dictionary: &mut Dictionary,
    name: &str,
    metadata: &MetaData,
) -> Result<()> {
    into.extend_from_slice(&length(name)?.to_le_bytes());
    into.extend_from_slice(name.as_bytes());
    let metadata = dictionary.refer(metadata);
    into.push(metadata.index);
    if let Some(text) = metadata.inline {
        into.extend_from_slice(&length(&text)?.to_le_bytes());
        into.extend_from_slice(text.as_bytes());
    }
    Ok(())
}

/// What a property header says about the samples of a scalar or array property.
pub(crate) struct SampleLayout {
    pub(crate) data_type: DataType,
    pub(crate) array: bool,
    /// Every sample has one element.
    pub(crate) one_element: bool,
    /// Every sample has the same element count.
    pub(crate) homogeneous: bool,
    pub(crate) count: u32,
    /// The first sample that differs from sample 0; 0 if none does.
    pub(crate) first_changed: u32,
    /// The last sample that differs from the one before it; 0 if none does.
    pub(crate) last_changed: u32,
    pub(crate) time_sampling: u32,
}

/// Appends a property header to the header record of its compound. `layout` is `None` for a compound property.
pub(crate) fn encode_property_header(
    into: &mut Vec<u8>,
    dictionary: &mut Dictionary,
    name: &str,
    metadata: &MetaData,
    layout: Option<&SampleLayout>,
) -> Result<()> {
    let metadata = dictionary.refer(metadata);
    let mut info = u32::from(metadata.index) << bits::METADATA_SHIFT;
    let mut fields = Vec::with_capacity(6);
    match layout {
        None => info |= bits::COMPOUND,
        Some(layout) => {
            info |= match (layout.array, layout.one_element) {
                (false, _) => bits::SCALAR,
                (true, false) => bits::ARRAY,
                (true, true) => bits::SCALAR_LIKE_ARRAY,
            };
            info |= layout.data_type.pod.code() << bits::POD_SHIFT;
            info |= u32::from(layout.data_type.extent) << bits::EXTENT_SHIFT;
            if layout.homogeneous {
                info |= bits::HOMOGENEOUS;
            }
            fields.push(layout.count);
            if layout.last_changed == 0 {
                info |= bits::CONSTANT;
            } else if layout.first_changed != 1 || layout.last_changed != layout.count - 1 {
                info |= bits::HAS_CHANGED_RANGE;
                fields.extend([layout.first_changed, layout.last_changed]);
            }
            if layout.time_sampling != 0 {
                info |= bits::HAS_TIME_SAMPLING;
                fields.push(layout.time_sampling);
            }
        }
    }
    let name_len = length(name)?;
    let inline_len = metadata.inline.as_deref().map(length).transpose()?;
    let largest = fields
        .iter()
        .copied()
        .chain([name_len])
        .chain(inline_len)
        .max()
        .unwrap_or(0);
    let width = match largest {
        0..=0xff => 0,
        0x100..=0xffff => 1,
        _ => 2,
    };
    info |= width << bits::WIDTH_SHIFT;

    let put = |into: &mut Vec<u8>, value: u32| into.extend_from_slice(&value.to_le_bytes()[..1 << width]);
    into.extend_from_slice(&info.to_le_bytes());
    for field in fields {
        put(into, field);
    }
    put(into, name_len);
    into.extend_from_slice(name.as_bytes());
    if let (Some(text), Some(len)) = (metadata.inline, inline_len) {
        put(into, len);
        into.extend_from_slice(text.as_bytes());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::format::Pod;

    #[test]
    fn dictionary_reuses_entries_and_falls_back_to_inline_text() {
        let mut dictionary = Dictionary::default();
        let metadata = |value: &str| MetaData::from_pairs(&[("k", value)]);
        assert_eq!(dictionary.refer(&MetaData::new()).index, NO_METADATA);
        assert_eq!(dictionary.refer(&metadata("a")).index, 1);
        assert_eq!(dictionary.refer(&metadata("b")).index, 2);
        assert_eq!(dictionary.refer(&metadata("a")).index, 1);
        assert_eq!(dictionary.encoded, b"\x03k=a\x03k=b");
        assert_eq!(
            dictionary.refer(&metadata(&"x".repeat(254))).index,
            INLINE_METADATA
        );
        for i in 3..=254 {
            assert_eq!(dictionary.refer(&metadata(&i.to_string())).index, i as u8);
        }
        let overflow = dictionary.refer(&metadata("one more"));
        assert_eq!(
            (overflow.index, overflow.inline.as_deref()),
            (INLINE_METADATA, Some("k=one more"))
        );
    }

    #[test]
    fn a_constant_array_header_has_the_documented_bits() {
        let mut encoded = Vec::new();
        let layout = SampleLayout {
            data_type: DataType::new(Pod::Float32, 3),
            array: true,
            one_element: false,
            homogeneous: true,
            count: 1,
            first_changed: 0,
            last_changed: 0,
            time_sampling: 0,
        };
        encode_property_header(
            &mut encoded,
            &mut Dictionary::default(),
            "P",
            &MetaData::new(),
            Some(&layout),
        )
        .unwrap();
        let info: u32 = 2 | (10 << 4) | (1 << 10) | (1 << 11) | (3 << 12);
        assert_eq!(encoded, [&info.to_le_bytes()[..], &[1, 1, b'P']].concat());
    }

    #[test]
    fn changed_ranges_and_wide_fields_are_encoded() {
        let mut encoded = Vec::new();
        let layout = SampleLayout {
            data_type: DataType::new(Pod::Int32, 1),
            array: true,
            one_element: false,
            homogeneous: false,
            count: 300,
            first_changed: 5,
            last_changed: 7,
            time_sampling: 2,
        };
        encode_property_header(
            &mut encoded,
            &mut Dictionary::default(),
            "n",
            &MetaData::new(),
            Some(&layout),
        )
        .unwrap();
        let info: u32 = 2 | (1 << 2) | (6 << 4) | (1 << 8) | (1 << 9) | (1 << 12);
        let fields = [300u16, 5, 7, 2, 1].map(u16::to_le_bytes).concat();
        assert_eq!(encoded, [&info.to_le_bytes()[..], &fields, b"n"].concat());
    }
}
