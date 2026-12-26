// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/read/{archive,points}.rs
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
//! The archive reader: opening, and the samples of each schema.

use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use crate::element::{Element, decode};
use crate::error::{Error, Result};
use crate::format::{ARCHIVE_VERSION, DataType, Pod, names};
use crate::hash::DIGEST_LEN;
use crate::metadata::MetaData;
use crate::object::{MAX_DEPTH, ObjectId, ObjectKind};
use crate::read::headers::{Dictionary, decode_time_samplings};
use crate::read::ogawa::{OgawaReader, Record};
use crate::read::tree::{Object, Property, Samples, TreeReader, find};
use crate::sample::{
    AttributeValues, CurvesSample, GeomParam, GeomScope, PointsSample, PolyMeshSample, XformOp, XformSample,
};
use crate::time::{TimeSampling, TimeSamplingId};

/// How much structure an archive may have before opening it fails.
///
/// Sample data needs no limit here: it is read on request, and never more than the file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadLimits {
    /// The most objects.
    pub max_objects: usize,
    /// The most properties of all objects together.
    pub max_properties: usize,
    /// The deepest nesting of objects.
    pub max_depth: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        ReadLimits {
            max_objects: 1 << 20,
            max_properties: 1 << 22,
            max_depth: MAX_DEPTH,
        }
    }
}

/// Reads an archive.
///
/// Opening reads the hierarchy, the property headers and the time samplings. Sample data is read when one of the `read`
/// methods asks for it.
///
/// A file can be damaged in any way: the reader returns an error or the values it finds, and never allocates more
/// memory than the size of the file justifies. It does not verify the digests stored with samples, so changed bytes
/// inside sample data are read as they are.
pub struct ArchiveReader<R> {
    ogawa: OgawaReader<R>,
    metadata: MetaData,
    library_version: i32,
    time_samplings: Vec<TimeSampling>,
    objects: Vec<Object>,
}

impl ArchiveReader<BufReader<File>> {
    /// Opens the file at `path`.
    ///
    /// # Errors
    ///
    /// As [`new`](ArchiveReader::new).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::new(BufReader::new(File::open(path)?))
    }
}

impl<R: Read + Seek> ArchiveReader<R> {
    /// Opens the archive that fills `stream`, with the default [`ReadLimits`].
    ///
    /// # Errors
    ///
    /// - [`Error::NotOgawa`] if the stream is another format, which includes Alembic's older HDF5 files.
    /// - [`Error::Incomplete`] if the writer did not finish the archive.
    /// - [`Error::UnsupportedVersion`], [`Error::Corrupt`], [`Error::InvalidTimeSampling`] or
    ///   [`Error::LimitExceeded`] if the structure cannot be read.
    /// - [`Error::Io`] if the stream fails.
    pub fn new(stream: R) -> Result<Self> {
        Self::with_limits(stream, ReadLimits::default())
    }

    /// As [`new`](Self::new), with other limits.
    ///
    /// # Errors
    ///
    /// As [`new`](Self::new).
    pub fn with_limits(stream: R, limits: ReadLimits) -> Result<Self> {
        let (mut ogawa, root) = OgawaReader::open(stream)?;
        let root = ogawa.group(root)?;
        let [version, library, top, metadata, samplings, dictionary, ..] = root[..] else {
            return Err(Error::Corrupt("the root group is not that of an Alembic archive"));
        };
        let version = version_number(&ogawa.structure(version)?)?;
        if version != ARCHIVE_VERSION {
            return Err(Error::UnsupportedVersion(i64::from(version)));
        }
        let library_version = version_number(&ogawa.structure(library)?)?;
        let metadata = MetaData::deserialize(&String::from_utf8_lossy(&ogawa.structure(metadata)?));
        let time_samplings = decode_time_samplings(&ogawa.structure(samplings)?)?;
        let dictionary = Dictionary::decode(&ogawa.structure(dictionary)?)?;
        let objects = TreeReader {
            ogawa: &mut ogawa,
            dictionary: &dictionary,
            time_samplings: time_samplings.len(),
            limits,
            properties: 0,
        }
        .read(top)?;
        Ok(ArchiveReader {
            ogawa,
            metadata,
            library_version,
            time_samplings,
            objects,
        })
    }

    /// The metadata of the archive, such as the application that wrote it.
    pub fn metadata(&self) -> &MetaData {
        &self.metadata
    }

    /// The version of the Alembic library whose layout the file has, for example 10812 for 1.8.12.
    pub fn library_version(&self) -> i32 {
        self.library_version
    }

    /// A time sampling of the archive; `None` for an id of another archive.
    pub fn time_sampling(&self, id: TimeSamplingId) -> Option<&TimeSampling> {
        self.time_samplings.get(id.0 as usize)
    }

    /// An object of the archive; `None` for an id of another archive.
    pub fn object(&self, id: ObjectId) -> Option<&Object> {
        self.objects.get(id.index())
    }

    /// All objects, starting with the root. Parents come before their children.
    pub fn objects(&self) -> impl Iterator<Item = (ObjectId, &Object)> {
        (0..).map(ObjectId).zip(&self.objects)
    }

    /// The object at a path such as `/rig/skin`. The path `/` is the root.
    pub fn find(&self, path: &str) -> Option<ObjectId> {
        let names = path.strip_prefix('/')?;
        if names.is_empty() {
            return Some(ObjectId::ROOT);
        }
        names.split('/').try_fold(ObjectId::ROOT, |parent, name| {
            let children = self.object(parent)?.children().iter().copied();
            children
                .into_iter()
                .find(|&child| self.object(child).is_some_and(|child| child.name() == name))
        })
    }

    /// The path of an object, as [`find`](Self::find) takes it. Empty for an id of another archive.
    pub fn path(&self, id: ObjectId) -> String {
        let mut names = Vec::new();
        let mut next = self.object(id);
        while let Some(object) = next {
            match object.parent() {
                Some(parent) => {
                    names.push(object.name());
                    next = self.object(parent);
                }
                None if names.is_empty() => return "/".to_owned(),
                None => break,
            }
        }
        names.iter().rev().flat_map(|name| ["/", name]).collect()
    }

    /// How many elements a sample of a property has. `path` names the compounds from the object to the property.
    ///
    /// # Errors
    ///
    /// [`Error::WrongType`] if the property does not exist or holds strings, [`Error::NoSuchSample`], or
    /// [`Error::Corrupt`].
    pub fn element_count(&mut self, object: ObjectId, path: &[&str], sample: u32) -> Result<usize> {
        let samples = self
            .object(object)
            .and_then(|own| find(own.properties(), path))
            .and_then(Property::samples);
        let Some(samples) = samples else {
            return Err(self.wrong_type(object, path));
        };
        if sample >= samples.header.count {
            return Err(self.no_such_sample(object, sample, samples.header.count));
        }
        let width = element_width(samples.header.data_type).ok_or_else(|| self.wrong_type(object, path))?;
        let (_, len) = self.sample_body(samples, sample)?;
        if len % width as u64 != 0 {
            return Err(PARTIAL_ELEMENT);
        }
        usize::try_from(len / width as u64).map_err(|_| Error::Corrupt("a sample does not fit in memory"))
    }

    /// Reads a sample of a transform. A transform without samples is the identity at any index.
    ///
    /// # Errors
    ///
    /// As [`read_curves`](Self::read_curves).
    pub fn read_xform(&mut self, object: ObjectId, sample: u32) -> Result<XformSample> {
        self.check_kind(object, ObjectKind::Xform, "a transform")?;
        if self.objects[object.index()].sample_count() == 0 {
            return Ok(XformSample::default());
        }
        let mut source = self.source(object, sample, names::XFORM_COMPOUND)?;
        let mut result = XformSample::default();
        if let Some(inherits) = source.packed(names::INHERITS, Pod::Bool)? {
            result.inherits = inherits.first().is_none_or(|&byte| byte != 0);
        }
        let codes = source.packed(names::OPS, Pod::Uint8)?.unwrap_or_default();
        let channels = source.packed(names::VALS, Pod::Float64)?;
        let channels = channels
            .as_deref()
            .map(|bytes| decode::<f64>(bytes).ok_or(PARTIAL_ELEMENT))
            .transpose()?;
        let mut rest = channels.as_deref();
        for code in codes {
            // The low half is a hint for editors.
            let code = code >> 4;
            let op = match &mut rest {
                None => XformOp::identity(code),
                Some(rest) => XformOp::channel_count(code)
                    .and_then(|count| rest.split_at_checked(count))
                    .and_then(|(own, after)| {
                        *rest = after;
                        XformOp::from_channels(code, own)
                    }),
            };
            match op {
                Some(op) => result.ops.push(op),
                None => return Err(source.invalid("an operation is unknown or lacks values".to_owned())),
            }
        }
        Ok(result)
    }

    /// Reads a sample of a polygon mesh.
    ///
    /// # Errors
    ///
    /// As [`read_curves`](Self::read_curves).
    pub fn read_poly_mesh(&mut self, object: ObjectId, sample: u32) -> Result<PolyMeshSample> {
        self.check_kind(object, ObjectKind::PolyMesh, "a polygon mesh")?;
        let mut source = self.source(object, sample, names::GEOM_COMPOUND)?;
        let result = PolyMeshSample {
            positions: source.required(names::POSITIONS)?,
            face_counts: source.unsigned(names::FACE_COUNTS)?,
            face_indices: source.unsigned(names::FACE_INDICES)?,
            normals: source.param(&[names::NORMALS])?,
            uvs: source.param(&[names::UVS])?,
        };
        source.checked(result.check_topology())?;
        Ok(result)
    }

    /// Reads a sample of a set of curves.
    ///
    /// The vertex counts of the result add up to its positions, and indexed values exist. Whether an optional array has
    /// one value for every element of its scope is not checked, because files in use deviate from that.
    ///
    /// # Errors
    ///
    /// - [`Error::WrongObject`] if `object` is not a set of curves, or [`Error::NoSuchSample`] if `sample` is not below
    ///   its [`sample_count`](Object::sample_count).
    /// - [`Error::MissingProperty`] or [`Error::WrongType`] if the object does not follow its schema.
    /// - [`Error::InvalidSample`] if counts or indices contradict each other.
    /// - [`Error::Corrupt`] or [`Error::Io`] if the data cannot be read.
    pub fn read_curves(&mut self, object: ObjectId, sample: u32) -> Result<CurvesSample> {
        self.check_kind(object, ObjectKind::Curves, "a set of curves")?;
        let mut source = self.source(object, sample, names::GEOM_COMPOUND)?;
        let mut result = CurvesSample {
            positions: source.required(names::POSITIONS)?,
            vertex_counts: source.unsigned(names::CURVE_COUNTS)?,
            widths: source.param(&[names::CURVE_WIDTHS])?,
            normals: source.param(&[names::NORMALS])?,
            uvs: source.param(&[names::UVS])?,
            ..CurvesSample::default()
        };
        let basis_and_type: Vec<[u8; 4]> = source.required(names::CURVE_BASIS_AND_TYPE)?;
        let known = basis_and_type
            .first()
            .and_then(|&bytes| result.set_basis_and_type(bytes));
        if known.is_none() {
            return Err(source.invalid("the curve type, periodicity or basis is unknown".to_owned()));
        }
        source.checked(result.check_topology())?;
        Ok(result)
    }

    /// Reads a sample of a point cloud. Attributes that are not one to three 32-bit floats per element are left out;
    /// [`Object::properties`] lists them.
    ///
    /// # Errors
    ///
    /// As [`read_curves`](Self::read_curves).
    pub fn read_points(&mut self, object: ObjectId, sample: u32) -> Result<PointsSample> {
        self.check_kind(object, ObjectKind::Points, "a point cloud")?;
        let attributes: Vec<(String, Option<DataType>)> = find(
            self.objects[object.index()].properties(),
            &[names::GEOM_COMPOUND, names::ARB_GEOM_PARAMS],
        )
        .map(Property::children)
        .unwrap_or_default()
        .iter()
        .map(|attribute| {
            let values = find(attribute.children(), &[names::PARAM_VALUES]).unwrap_or(attribute);
            (attribute.name().to_owned(), values.data_type())
        })
        .collect();
        let mut source = self.source(object, sample, names::GEOM_COMPOUND)?;
        let mut result = PointsSample {
            positions: source.required(names::POSITIONS)?,
            // Every point cloud has this property; it is empty when the points have no ids.
            ids: source
                .optional(&[names::POINT_IDS])?
                .filter(|ids: &Vec<u64>| !ids.is_empty()),
            velocities: source.optional(&[names::VELOCITIES])?,
            widths: source.param(&[names::POINT_WIDTHS])?,
            attributes: Vec::new(),
        };
        for (name, data_type) in attributes {
            let path = [names::ARB_GEOM_PARAMS, name.as_str()];
            let values = match data_type {
                Some(f32::TYPE) => source.param(&path)?.map(AttributeValues::Float),
                Some(<[f32; 2]>::TYPE) => source.param(&path)?.map(AttributeValues::Float2),
                Some(<[f32; 3]>::TYPE) => source.param(&path)?.map(AttributeValues::Float3),
                _ => None,
            };
            result.attributes.extend(values.map(|values| (name, values)));
        }
        Ok(result)
    }

    fn check_kind(&self, id: ObjectId, kind: ObjectKind, expected: &'static str) -> Result<()> {
        match self.object(id) {
            Some(object) if object.kind() == kind => Ok(()),
            _ => Err(Error::WrongObject { expected }),
        }
    }

    fn source(&mut self, object: ObjectId, sample: u32, compound: &'static str) -> Result<Source<'_, R>> {
        let count = self.object(object).map_or(0, Object::sample_count);
        if sample >= count {
            return Err(self.no_such_sample(object, sample, count));
        }
        Ok(Source {
            archive: self,
            object,
            sample,
            compound,
        })
    }

    /// The position and byte length of the values of a sample.
    fn sample_body(&mut self, samples: Samples, sample: u32) -> Result<(u64, u64)> {
        let stored = u64::from(samples.header.stored_index(sample));
        // Array samples are pairs of values and dimensions.
        let child = if samples.header.array { stored * 2 } else { stored };
        let record = self.ogawa.child(samples.group, child)?;
        self.values_body(record)
    }

    /// The values of a sample record follow a digest; an empty record is a sample without elements.
    fn values_body(&mut self, record: Record) -> Result<(u64, u64)> {
        let (position, len) = self.ogawa.data_body(record)?;
        if len == 0 {
            return Ok((position, 0));
        }
        let digest = DIGEST_LEN as u64;
        let len = len
            .checked_sub(digest)
            .ok_or(Error::Corrupt("a sample is shorter than its digest"))?;
        Ok((position + digest, len))
    }

    fn wrong_type(&self, object: ObjectId, path: &[&str]) -> Error {
        Error::WrongType {
            object: self.path(object),
            property: path.join("/"),
        }
    }

    fn no_such_sample(&self, object: ObjectId, index: u32, count: u32) -> Error {
        Error::NoSuchSample {
            object: self.path(object),
            index,
            count,
        }
    }
}

const PARTIAL_ELEMENT: Error = Error::Corrupt("a sample ends inside an element");

/// One sample of the schema compound of an object.
struct Source<'a, R> {
    archive: &'a mut ArchiveReader<R>,
    object: ObjectId,
    sample: u32,
    compound: &'static str,
}

impl<R: Read + Seek> Source<'_, R> {
    fn property(&self, path: &[&str]) -> Option<&Property> {
        let compound = find(self.archive.object(self.object)?.properties(), &[self.compound])?;
        find(compound.children(), path)
    }

    /// The bytes of the property's sample if `fits` accepts its type. A property with fewer samples than the object
    /// keeps its last value; one without samples counts as missing.
    fn bytes(&mut self, path: &[&str], fits: impl FnOnce(DataType) -> bool) -> Result<Option<Vec<u8>>> {
        let Some(property) = self.property(path) else {
            return Ok(None);
        };
        let Some(samples) = property
            .samples()
            .filter(|samples| fits(samples.header.data_type))
        else {
            return Err(self.archive.wrong_type(self.object, path));
        };
        let Some(last) = samples.header.count.checked_sub(1) else {
            return Ok(None);
        };
        let (position, len) = self.archive.sample_body(samples, self.sample.min(last))?;
        self.archive.ogawa.bytes(position, len).map(Some)
    }

    fn optional<E: Element>(&mut self, path: &[&str]) -> Result<Option<Vec<E>>> {
        self.bytes(path, |data_type| data_type == E::TYPE)?
            .map(|bytes| decode(&bytes).ok_or(PARTIAL_ELEMENT))
            .transpose()
    }

    fn required<E: Element>(&mut self, name: &'static str) -> Result<Vec<E>> {
        self.optional(&[name])?.ok_or_else(|| Error::MissingProperty {
            object: self.archive.path(self.object),
            property: name,
        })
    }

    /// Counts and indices, which the format stores as signed numbers.
    fn unsigned(&mut self, name: &'static str) -> Result<Vec<u32>> {
        let values: Vec<i32> = self.required(name)?;
        let unsigned: Option<Vec<u32>> = values.iter().map(|&value| u32::try_from(value).ok()).collect();
        unsigned.ok_or_else(|| self.invalid(format!("`{name}` has a negative value")))
    }

    /// A list of numbers that is one element of any extent, or an array when it is long.
    fn packed(&mut self, name: &str, pod: Pod) -> Result<Option<Vec<u8>>> {
        self.bytes(&[name], |data_type| data_type.pod == pod)
    }

    /// A geometry parameter: an array, or a compound of values and indices.
    fn param<E: Element>(&mut self, path: &[&str]) -> Result<Option<GeomParam<E>>> {
        let Some(property) = self.property(path) else {
            return Ok(None);
        };
        let scope = GeomScope::from_code(property.metadata().get("geoScope"));
        let (values, indices) = if property.samples().is_some() {
            (self.optional(path)?, None)
        } else {
            let values = self.optional(&[path, &[names::PARAM_VALUES]].concat())?;
            (values, self.optional(&[path, &[names::PARAM_INDICES]].concat())?)
        };
        let Some(values) = values else {
            return Ok(None);
        };
        let param = GeomParam {
            scope,
            values,
            indices,
        };
        self.checked(param.check_indices())?;
        Ok(Some(param))
    }

    fn checked(&self, check: Result<(), String>) -> Result<()> {
        check.map_err(|reason| self.invalid(reason))
    }

    fn invalid(&self, reason: String) -> Error {
        Error::InvalidSample {
            object: self.archive.path(self.object),
            reason,
        }
    }
}

/// The byte size of one element; `None` for strings, whose elements have no fixed size.
fn element_width(data_type: DataType) -> Option<usize> {
    let component = match data_type.pod {
        Pod::Bool | Pod::Uint8 | Pod::Int8 => 1,
        Pod::Uint16 | Pod::Int16 | Pod::Float16 => 2,
        Pod::Uint32 | Pod::Int32 | Pod::Float32 => 4,
        Pod::Uint64 | Pod::Int64 | Pod::Float64 => 8,
        Pod::String | Pod::WideString => return None,
    };
    Some(component * usize::from(data_type.extent)).filter(|&width| width > 0)
}

fn version_number(bytes: &[u8]) -> Result<i32> {
    let bytes = bytes
        .try_into()
        .map_err(|_| Error::Corrupt("a version record is not one number"))?;
    Ok(i32::from_le_bytes(bytes))
}
