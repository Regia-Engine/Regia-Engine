// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/read/tree.rs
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
//! The objects and properties of an archive, read when it is opened.

use std::io::{Read, Seek};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::format::{DataType, names};
use crate::metadata::MetaData;
use crate::object::{ObjectId, ObjectKind};
use crate::read::archive::ReadLimits;
use crate::read::headers::{
    Dictionary, PropertyHeader, SampleHeader, decode_object_headers, decode_property_headers,
};
use crate::read::ogawa::{OgawaReader, Record};
use crate::time::TimeSamplingId;

/// The deepest nesting of compound properties. The schemas need three levels.
const MAX_PROPERTY_DEPTH: usize = 32;

/// An object of an archive that was opened for reading.
#[derive(Debug)]
pub struct Object {
    name: String,
    parent: Option<ObjectId>,
    children: Vec<ObjectId>,
    kind: ObjectKind,
    metadata: Arc<MetaData>,
    properties: Vec<Property>,
    samples: (u32, TimeSamplingId),
}

impl Object {
    /// The name, unique among the siblings. The root has none.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The object above this one; `None` for the root.
    pub fn parent(&self) -> Option<ObjectId> {
        self.parent
    }

    /// The objects below this one, in file order.
    pub fn children(&self) -> &[ObjectId] {
        &self.children
    }

    /// What the object holds.
    pub fn kind(&self) -> ObjectKind {
        self.kind
    }

    /// The metadata, which names the schema.
    pub fn metadata(&self) -> &MetaData {
        &self.metadata
    }

    /// The raw properties. The `read` methods of [`ArchiveReader`](crate::ArchiveReader) interpret them; this list is
    /// for tools that show what a file contains.
    pub fn properties(&self) -> &[Property] {
        &self.properties
    }

    /// How many samples the object has: the largest count among its properties. A static object has one.
    pub fn sample_count(&self) -> u32 {
        self.samples.0
    }

    /// The time sampling of those samples.
    pub fn time_sampling(&self) -> TimeSamplingId {
        self.samples.1
    }
}

/// Whether a property holds other properties or samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PropertyKind {
    /// A named group of properties.
    Compound,
    /// Samples of one element.
    Scalar,
    /// Samples of any number of elements.
    Array,
}

/// A property of an [`Object`].
#[derive(Debug)]
pub struct Property {
    name: String,
    metadata: Arc<MetaData>,
    content: Content,
}

#[derive(Debug)]
enum Content {
    Compound(Vec<Property>),
    Samples(Samples),
}

/// Where the samples of a property are.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Samples {
    pub(crate) header: SampleHeader,
    pub(crate) group: Record,
}

impl Property {
    /// The name, unique in its compound.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The metadata, for example the scope of a geometry parameter.
    pub fn metadata(&self) -> &MetaData {
        &self.metadata
    }

    /// Whether this is a compound, a scalar or an array.
    pub fn kind(&self) -> PropertyKind {
        match &self.content {
            Content::Compound(_) => PropertyKind::Compound,
            Content::Samples(samples) if samples.header.array => PropertyKind::Array,
            Content::Samples(_) => PropertyKind::Scalar,
        }
    }

    /// The element type; `None` for a compound.
    pub fn data_type(&self) -> Option<DataType> {
        self.samples().map(|samples| samples.header.data_type)
    }

    /// The number of samples; 0 for a compound.
    pub fn sample_count(&self) -> u32 {
        self.samples().map_or(0, |samples| samples.header.count)
    }

    /// The time sampling; `None` for a compound.
    pub fn time_sampling(&self) -> Option<TimeSamplingId> {
        self.samples()
            .map(|samples| TimeSamplingId(samples.header.time_sampling))
    }

    /// The properties inside a compound.
    pub fn children(&self) -> &[Property] {
        match &self.content {
            Content::Compound(children) => children,
            Content::Samples(_) => &[],
        }
    }

    pub(crate) fn samples(&self) -> Option<Samples> {
        match &self.content {
            Content::Compound(_) => None,
            Content::Samples(samples) => Some(*samples),
        }
    }

    /// The largest sample count in this property and the time sampling that goes with it.
    fn longest(&self) -> (u32, TimeSamplingId) {
        match &self.content {
            Content::Compound(children) => longest(children),
            Content::Samples(samples) => (samples.header.count, TimeSamplingId(samples.header.time_sampling)),
        }
    }
}

fn longest(properties: &[Property]) -> (u32, TimeSamplingId) {
    let mut longest = (0, TimeSamplingId::STATIC);
    for own in properties.iter().map(Property::longest) {
        if own.0 > longest.0 {
            longest = own;
        }
    }
    longest
}

/// Finds a property by its path of names.
pub(crate) fn find<'a>(properties: &'a [Property], path: &[&str]) -> Option<&'a Property> {
    let (name, inner) = path.split_first()?;
    let property = properties.iter().find(|property| property.name == *name)?;
    if inner.is_empty() {
        Some(property)
    } else {
        find(property.children(), inner)
    }
}

pub(crate) struct TreeReader<'a, R> {
    pub(crate) ogawa: &'a mut OgawaReader<R>,
    pub(crate) dictionary: &'a Dictionary,
    pub(crate) time_samplings: usize,
    pub(crate) limits: ReadLimits,
    pub(crate) properties: usize,
}

impl<R: Read + Seek> TreeReader<'_, R> {
    /// Reads the hierarchy below `top`. Parents come before their children in the list.
    pub(crate) fn read(&mut self, top: Record) -> Result<Vec<Object>> {
        let mut objects = vec![Object {
            name: String::new(),
            parent: None,
            children: Vec::new(),
            kind: ObjectKind::Group,
            metadata: self.dictionary.empty(),
            properties: Vec::new(),
            samples: (0, TimeSamplingId::STATIC),
        }];
        // The record and depth of each object, in the order of `objects`.
        let mut records = vec![(top, 0)];
        let mut index = 0;
        while let Some(&(record, depth)) = records.get(index) {
            let mut children = self.ogawa.group(record)?.into_iter();
            if let (Some(properties), Some(headers)) = (children.next(), children.next_back()) {
                objects[index].properties = self.compound(properties, 0)?;
                objects[index].samples = longest(&objects[index].properties);
                let headers = decode_object_headers(&self.ogawa.structure(headers)?, self.dictionary)?;
                if headers.len() != children.len() {
                    return Err(Error::Corrupt(
                        "an object has another number of children than headers",
                    ));
                }
                if !headers.is_empty() && depth >= self.limits.max_depth {
                    return Err(exceeded("levels of objects", self.limits.max_depth));
                }
                if headers.len() > self.limits.max_objects.saturating_sub(objects.len() - 1) {
                    return Err(exceeded("objects", self.limits.max_objects));
                }
                for (header, child) in headers.into_iter().zip(children) {
                    let id =
                        u32::try_from(objects.len()).map_err(|_| exceeded("objects", u32::MAX as usize))?;
                    objects[index].children.push(ObjectId(id));
                    objects.push(Object {
                        name: header.name,
                        parent: Some(ObjectId(index as u32)),
                        children: Vec::new(),
                        kind: kind(&header.metadata),
                        metadata: header.metadata,
                        properties: Vec::new(),
                        samples: (0, TimeSamplingId::STATIC),
                    });
                    records.push((child, depth + 1));
                }
            }
            index += 1;
        }
        Ok(objects)
    }

    fn compound(&mut self, record: Record, depth: usize) -> Result<Vec<Property>> {
        let mut children = self.ogawa.group(record)?.into_iter();
        let Some(headers) = children.next_back() else {
            return Ok(Vec::new());
        };
        if depth >= MAX_PROPERTY_DEPTH {
            return Err(exceeded("levels of properties", MAX_PROPERTY_DEPTH));
        }
        let headers = decode_property_headers(&self.ogawa.structure(headers)?, self.dictionary)?;
        if headers.len() != children.len() {
            return Err(Error::Corrupt(
                "a compound has another number of properties than headers",
            ));
        }
        self.properties = self.properties.saturating_add(headers.len());
        if self.properties > self.limits.max_properties {
            return Err(exceeded("properties", self.limits.max_properties));
        }
        headers
            .into_iter()
            .zip(children)
            .map(|(header, group)| self.property(header, group, depth))
            .collect()
    }

    fn property(&mut self, header: PropertyHeader, group: Record, depth: usize) -> Result<Property> {
        let content = match header.samples {
            None => Content::Compound(self.compound(group, depth + 1)?),
            Some(header) if header.time_sampling as usize >= self.time_samplings => {
                return Err(Error::Corrupt(
                    "a property refers to a time sampling that does not exist",
                ));
            }
            Some(header) => Content::Samples(Samples { header, group }),
        };
        Ok(Property {
            name: header.name,
            metadata: header.metadata,
            content,
        })
    }
}

fn exceeded(what: &'static str, limit: usize) -> Error {
    Error::LimitExceeded { what, limit }
}

fn kind(metadata: &MetaData) -> ObjectKind {
    match metadata.get(names::SCHEMA_KEY) {
        None => ObjectKind::Group,
        Some(names::XFORM) => ObjectKind::Xform,
        Some(names::POLY_MESH) => ObjectKind::PolyMesh,
        Some(names::CURVES) => ObjectKind::Curves,
        Some(names::POINTS) => ObjectKind::Points,
        Some(_) => ObjectKind::Other,
    }
}
