// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/write/{compound,points}.rs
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
//! The properties of an object while its samples are written.

use std::io::{Seek, Write};

use crate::element::{Element, encode};
use crate::error::{Error, Result};
use crate::format::{DataType, Pod, names};
use crate::hash::{DIGEST_LEN, digest};
use crate::metadata::MetaData;
use crate::sample::GeomParam;
use crate::write::headers::{Dictionary, SampleLayout, encode_property_header};
use crate::write::ogawa::{Child, OgawaWriter};

/// The container and the metadata texts all headers share.
pub(crate) struct Output<W: Write> {
    pub(crate) ogawa: OgawaWriter<W>,
    pub(crate) dictionary: Dictionary,
}

/// The stored samples of one property. A sample equal to the one before it is not written again.
struct Track {
    layout: SampleLayout,
    /// Sample 0, then samples `first_changed..=last_changed`.
    stored: Vec<Child>,
    /// The digest and byte length of the latest sample.
    latest: ([u8; DIGEST_LEN], usize),
    /// The element count of sample 0.
    elements: usize,
    /// A digest over all samples.
    identity: [u8; DIGEST_LEN],
}

impl Track {
    fn new(data_type: DataType, array: bool, time_sampling: u32) -> Self {
        Track {
            layout: SampleLayout {
                data_type,
                array,
                one_element: true,
                homogeneous: true,
                count: 0,
                first_changed: 0,
                last_changed: 0,
                time_sampling,
            },
            stored: Vec::new(),
            latest: ([0; DIGEST_LEN], 0),
            elements: 0,
            identity: [0; DIGEST_LEN],
        }
    }

    fn push<W: Write + Seek>(
        &mut self,
        ogawa: &mut OgawaWriter<W>,
        bytes: &[u8],
        elements: usize,
    ) -> Result<()> {
        let key = (digest(bytes), bytes.len());
        let index = self.layout.count;
        let count = index.checked_add(1).ok_or(Error::TooLarge {
            what: "the number of samples",
        })?;
        if index == 0 || key != self.latest {
            let sample = if bytes.is_empty() {
                Child::EMPTY_DATA
            } else {
                ogawa.write_data(&[&key.0, bytes])?
            };
            if index == 0 {
                self.elements = elements;
            } else {
                if self.layout.first_changed == 0 {
                    self.layout.first_changed = index;
                } else if let Some(&previous) = self.stored.last() {
                    // Repeats between two changes refer to the record they repeat.
                    let repeats = index - self.layout.last_changed - 1;
                    self.stored
                        .extend(std::iter::repeat_n(previous, repeats as usize));
                }
                self.layout.last_changed = index;
            }
            self.stored.push(sample);
        }
        self.latest = key;
        self.layout.count = count;
        self.layout.one_element &= elements == 1;
        self.layout.homogeneous &= elements == self.elements;
        self.identity = digest(&[self.identity, key.0].concat());
        Ok(())
    }

    fn write_group<W: Write + Seek>(&self, ogawa: &mut OgawaWriter<W>) -> Result<Child> {
        if self.layout.array {
            // Each sample of an array has a second record with its dimensions, empty for one dimension.
            let children: Vec<Child> = self
                .stored
                .iter()
                .flat_map(|&sample| [sample, Child::EMPTY_DATA])
                .collect();
            ogawa.write_group(&children)
        } else {
            ogawa.write_group(&self.stored)
        }
    }
}

/// A compound property around a field: its name and metadata.
pub(crate) type Group = (String, MetaData);

/// One property that holds samples, with the compounds it is nested in, outermost first.
struct Field {
    groups: Vec<Group>,
    name: String,
    metadata: MetaData,
    track: Track,
}

/// The fields of an object in file order. The first sample defines them; every later sample has the same ones.
#[derive(Default)]
pub(crate) struct Fields {
    fields: Vec<Field>,
}

/// Whether [`Visit`] compares a sample with the existing fields or writes it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pass {
    /// Nothing is written, so a sample with another layout leaves the archive unchanged.
    Check,
    Write,
}

/// Goes through the fields of one sample in file order.
pub(crate) struct Visit<'a, W: Write> {
    pub(crate) output: &'a mut Output<W>,
    pub(crate) fields: &'a mut Fields,
    pub(crate) pass: Pass,
    pub(crate) time_sampling: u32,
    pub(crate) groups: Vec<Group>,
    cursor: usize,
}

/// The name of the first property that differs from the layout of the first sample.
pub(crate) type Mismatch = String;

/// The name of a property as callers know it: the parts of an indexed parameter go by the name of the parameter.
fn shown_name<'a>(groups: &'a [Group], name: &'a str) -> &'a str {
    match groups.last() {
        Some((group, _)) if name == names::PARAM_VALUES || name == names::PARAM_INDICES => group,
        _ => name,
    }
}

impl<'a, W: Write + Seek> Visit<'a, W> {
    pub(crate) fn new(
        output: &'a mut Output<W>,
        fields: &'a mut Fields,
        pass: Pass,
        time_sampling: u32,
        group: Group,
    ) -> Self {
        Visit {
            output,
            fields,
            pass,
            time_sampling,
            groups: vec![group],
            cursor: 0,
        }
    }

    /// Visits a field of `elements` elements whose file bytes come from `bytes`.
    pub(crate) fn raw(
        &mut self,
        name: &str,
        metadata: MetaData,
        (data_type, array): (DataType, bool),
        elements: usize,
        bytes: impl FnOnce() -> Vec<u8>,
    ) -> Result<Result<(), Mismatch>> {
        let cursor = self.cursor;
        self.cursor += 1;
        match self.fields.fields.get(cursor) {
            Some(field) => {
                let same = field.name == name
                    && field.groups == self.groups
                    && field.metadata == metadata
                    && field.track.layout.data_type == data_type
                    && field.track.layout.array == array;
                if !same {
                    let shown = shown_name(&self.groups, name);
                    // If this property comes later in the layout, the sample lacks the one expected here.
                    let comes_later = self.fields.fields[cursor..]
                        .iter()
                        .any(|later| shown_name(&later.groups, &later.name) == shown);
                    let differs = if comes_later {
                        shown_name(&field.groups, &field.name)
                    } else {
                        shown
                    };
                    return Ok(Err(differs.to_owned()));
                }
            }
            None if self.pass == Pass::Check => {
                return Ok(Err(shown_name(&self.groups, name).to_owned()));
            }
            None => self.fields.fields.push(Field {
                groups: self.groups.clone(),
                name: name.to_owned(),
                metadata,
                track: Track::new(data_type, array, self.time_sampling),
            }),
        }
        if self.pass == Pass::Write {
            let track = &mut self.fields.fields[cursor].track;
            track.push(&mut self.output.ogawa, &bytes(), elements)?;
        }
        Ok(Ok(()))
    }

    pub(crate) fn array<E: Element>(
        &mut self,
        name: &str,
        metadata: MetaData,
        values: &[E],
    ) -> Result<Result<(), Mismatch>> {
        self.raw(name, metadata, (E::TYPE, true), values.len(), || encode(values))
    }

    pub(crate) fn scalar<E: Element>(
        &mut self,
        name: &str,
        metadata: MetaData,
        value: E,
    ) -> Result<Result<(), Mismatch>> {
        self.raw(name, metadata, (E::TYPE, false), 1, || encode(&[value]))
    }

    pub(crate) fn flag(&mut self, name: &str, value: bool) -> Result<Result<(), Mismatch>> {
        let data_type = DataType::new(Pod::Bool, 1);
        self.raw(name, MetaData::new(), (data_type, false), 1, || {
            vec![u8::from(value)]
        })
    }

    /// Visits a geometry parameter: one array, or a compound of values and indices.
    pub(crate) fn param<E: Element>(
        &mut self,
        name: &str,
        interpretation: &str,
        param: &GeomParam<E>,
    ) -> Result<Result<(), Mismatch>> {
        let extent = E::TYPE.extent.to_string();
        let metadata = MetaData::from_pairs(&[
            ("arrayExtent", "1"),
            ("geoScope", param.scope.code()),
            ("interpretation", interpretation),
            ("isGeomParam", "true"),
            ("podExtent", &extent),
            ("podName", E::TYPE.pod.name()),
        ]);
        let Some(indices) = &param.indices else {
            return self.array(name, metadata, &param.values);
        };
        self.groups.push((name.to_owned(), metadata));
        let values = MetaData::from_pairs(&[("interpretation", interpretation)]);
        let visited = match self.array(names::PARAM_VALUES, values, &param.values)? {
            Ok(()) => self.array(names::PARAM_INDICES, MetaData::new(), indices),
            Err(mismatch) => Ok(Err(mismatch)),
        };
        self.groups.pop();
        visited
    }

    /// The first field of the layout this sample did not visit.
    pub(crate) fn unvisited(&self) -> Option<Mismatch> {
        self.fields
            .fields
            .get(self.cursor)
            .map(|field| shown_name(&field.groups, &field.name).to_owned())
    }
}

impl Fields {
    /// Whether no sample was written yet.
    pub(crate) fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Adds an array with one constant sample beside the last field.
    pub(crate) fn append<W: Write + Seek, E: Element>(
        &mut self,
        output: &mut Output<W>,
        name: &str,
        values: &[E],
    ) -> Result<()> {
        let mut track = Track::new(E::TYPE, true, 0);
        track.push(&mut output.ogawa, &encode(values), values.len())?;
        self.fields.push(Field {
            groups: self
                .fields
                .last()
                .map(|last| last.groups.clone())
                .unwrap_or_default(),
            name: name.to_owned(),
            metadata: MetaData::new(),
            track,
        });
        Ok(())
    }

    /// Writes the property groups and headers; returns the record of the outer compound and a digest of its content.
    pub(crate) fn finish<W: Write + Seek>(
        &self,
        output: &mut Output<W>,
    ) -> Result<(Child, [u8; DIGEST_LEN])> {
        write_compound(&self.fields, 0, output)
    }
}

/// Writes the compound that `fields` share at `depth` groups down. Fields of one inner compound follow each other.
fn write_compound<W: Write + Seek>(
    mut fields: &[Field],
    depth: usize,
    output: &mut Output<W>,
) -> Result<(Child, [u8; DIGEST_LEN])> {
    let mut children = Vec::new();
    let mut headers = Vec::new();
    let mut identity = Vec::new();
    while let Some(field) = fields.first() {
        let taken = match field.groups.get(depth) {
            None => {
                children.push(field.track.write_group(&mut output.ogawa)?);
                encode_property_header(
                    &mut headers,
                    &mut output.dictionary,
                    &field.name,
                    &field.metadata,
                    Some(&field.track.layout),
                )?;
                identity.extend_from_slice(&field.track.identity);
                1
            }
            Some(group) => {
                let inside = fields
                    .iter()
                    .take_while(|other| other.groups.get(depth) == Some(group))
                    .count();
                let (child, content) = write_compound(&fields[..inside], depth + 1, output)?;
                children.push(child);
                encode_property_header(&mut headers, &mut output.dictionary, &group.0, &group.1, None)?;
                identity.extend_from_slice(&content);
                inside
            }
        };
        fields = &fields[taken..];
    }
    if !children.is_empty() {
        children.push(output.ogawa.write_data(&[&headers])?);
    }
    identity.extend_from_slice(&headers);
    Ok((output.ogawa.write_group(&children)?, digest(&identity)))
}
