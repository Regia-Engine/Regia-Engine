// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/write/{archive,points}.rs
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
//! The archive writer: hierarchy, samples and the archive's top records.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Seek, Write};
use std::path::Path;

use crate::element::encode;
use crate::error::{Error, Result};
use crate::format::{ARCHIVE_VERSION, DataType, HIERARCHY_HASHES_LEN, LIBRARY_VERSION, Pod, names};
use crate::hash::digest;
use crate::metadata::MetaData;
use crate::object::{MAX_DEPTH, ObjectId, ObjectKind};
use crate::sample::{
    AttributeValues, CurvesSample, GeomScope, PointsSample, PolyMeshSample, XformOp, XformSample, bounds,
};
use crate::time::{TimeSampling, TimeSamplingId};
use crate::write::fields::{Fields, Mismatch, Output, Pass, Visit};
use crate::write::headers::{Dictionary, encode_object_header};
use crate::write::ogawa::{Child, OgawaWriter};

/// Largest extent a scalar property can have.
const MAX_EXTENT: usize = u8::MAX as usize;

struct Object {
    name: String,
    parent: usize,
    depth: usize,
    kind: ObjectKind,
    metadata: MetaData,
    time_sampling: u32,
    samples: u32,
    fields: Fields,
    xform: XformTrack,
}

/// What later samples of a transform are compared with.
#[derive(Default)]
struct XformTrack {
    op_codes: Vec<u8>,
    first_channels: Vec<f64>,
    animated: Vec<bool>,
}

/// Writes an archive.
///
/// Objects are added under [`ObjectId::ROOT`] or under each other, each with a time sampling, and get their samples in
/// time order. Samples of different objects can be written in any order, so a tool can write frame by frame. Sample
/// data goes to the stream at once and only small records stay in memory. A sample equal to the previous one takes no
/// space.
///
/// The archive is complete only after [`finish`](ArchiveWriter::finish). A file whose writer was dropped before that is
/// marked as unfinished, and readers refuse it.
pub struct ArchiveWriter<W: Write> {
    output: Output<W>,
    metadata: MetaData,
    /// Each sampling with the largest sample count of its objects.
    time_samplings: Vec<(TimeSampling, u32)>,
    objects: Vec<Object>,
    /// Parent and name of every object.
    names: HashSet<(usize, String)>,
}

impl ArchiveWriter<File> {
    /// Creates the file at `path`, replacing an existing one, and starts an archive in it.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the file cannot be created.
    pub fn create(path: impl AsRef<Path>) -> Result<Self> {
        Self::new(File::create(path)?)
    }
}

impl<W: Write + Seek> ArchiveWriter<W> {
    /// Starts an archive at the start of `stream`. Writes are buffered.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] if the stream fails.
    pub fn new(stream: W) -> Result<Self> {
        let version = concat!(
            "Alembic 1.8.12 (written by regia_alembic ",
            env!("CARGO_PKG_VERSION"),
            ")"
        );
        Ok(ArchiveWriter {
            output: Output {
                ogawa: OgawaWriter::new(stream)?,
                dictionary: Dictionary::default(),
            },
            metadata: MetaData::from_pairs(&[("_ai_AlembicVersion", version)]),
            time_samplings: vec![(TimeSampling::default(), 0)],
            objects: vec![Object {
                name: names::TOP_OBJECT.to_owned(),
                parent: 0,
                depth: 0,
                kind: ObjectKind::Group,
                metadata: MetaData::new(),
                time_sampling: 0,
                samples: 0,
                fields: Fields::default(),
                xform: XformTrack::default(),
            }],
            names: HashSet::new(),
        })
    }

    /// The metadata of the archive. Alembic tools show the keys `_ai_Application`, `_ai_DateWritten` and
    /// `_ai_Description`.
    pub fn metadata_mut(&mut self) -> &mut MetaData {
        &mut self.metadata
    }

    /// Adds a time sampling for objects to use.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] if the archive cannot number another sampling.
    pub fn add_time_sampling(&mut self, sampling: TimeSampling) -> Result<TimeSamplingId> {
        let id = u32::try_from(self.time_samplings.len()).map_err(|_| Error::TooLarge {
            what: "the number of time samplings",
        })?;
        self.time_samplings.push((sampling, 0));
        Ok(TimeSamplingId(id))
    }

    /// Adds a transform. Without samples it is the identity.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidName`], [`Error::DuplicateName`], [`Error::TooDeep`], or [`Error::WrongObject`] for a parent or
    /// time sampling of another archive. The other `add` methods fail in the same cases.
    pub fn add_xform(&mut self, parent: ObjectId, name: &str, time: TimeSamplingId) -> Result<ObjectId> {
        let metadata = MetaData::from_pairs(&[
            (names::SCHEMA_KEY, names::XFORM),
            (
                names::SCHEMA_TITLE_KEY,
                &format!("{}:{}", names::XFORM, names::XFORM_COMPOUND),
            ),
        ]);
        self.add(parent, name, time, ObjectKind::Xform, metadata)
    }

    /// Adds a polygon mesh. It needs at least one sample.
    ///
    /// # Errors
    ///
    /// As [`add_xform`](Self::add_xform).
    pub fn add_poly_mesh(&mut self, parent: ObjectId, name: &str, time: TimeSamplingId) -> Result<ObjectId> {
        let metadata = geometry_metadata(names::POLY_MESH);
        self.add(parent, name, time, ObjectKind::PolyMesh, metadata)
    }

    /// Adds a set of curves. It needs at least one sample.
    ///
    /// # Errors
    ///
    /// As [`add_xform`](Self::add_xform).
    pub fn add_curves(&mut self, parent: ObjectId, name: &str, time: TimeSamplingId) -> Result<ObjectId> {
        let metadata = geometry_metadata(names::CURVES);
        self.add(parent, name, time, ObjectKind::Curves, metadata)
    }

    /// Adds a point cloud. It needs at least one sample.
    ///
    /// # Errors
    ///
    /// As [`add_xform`](Self::add_xform).
    pub fn add_points(&mut self, parent: ObjectId, name: &str, time: TimeSamplingId) -> Result<ObjectId> {
        let metadata = geometry_metadata(names::POINTS);
        self.add(parent, name, time, ObjectKind::Points, metadata)
    }

    /// Writes the next sample of a transform.
    ///
    /// # Errors
    ///
    /// [`Error::LayoutChanged`] if the operations differ in kind, number or order from the first sample, or the errors
    /// of [`write_curves`](Self::write_curves).
    pub fn write_xform(&mut self, object: ObjectId, sample: &XformSample) -> Result<()> {
        let codes: Vec<u8> = sample.ops.iter().map(XformOp::code).collect();
        let mut channels = Vec::new();
        for op in &sample.ops {
            op.put_channels(&mut channels);
        }
        let own = self.writable(object, ObjectKind::Xform)?;
        let track = &self.objects[own].xform;
        if self.objects[own].samples > 0 && track.op_codes != codes {
            return Err(self.layout_changed(own, names::OPS.to_owned()));
        }
        self.write(own, names::XFORM_COMPOUND, |visit| {
            chain(visit.flag(names::INHERITS, sample.inherits)?, || {
                if codes.is_empty() {
                    return Ok(Ok(()));
                }
                // The high half of each byte is the operation; the low half is a hint for editors, left at 0.
                let encoded = || codes.iter().map(|code| code << 4).collect();
                let (layout, elements) = extent_or_array(Pod::Uint8, codes.len());
                chain(
                    visit.raw(names::OPS, MetaData::new(), layout, elements, encoded)?,
                    || {
                        let (layout, elements) = extent_or_array(Pod::Float64, channels.len());
                        chain(
                            visit.raw(names::VALS, MetaData::new(), layout, elements, || {
                                encode(&channels)
                            })?,
                            || visit.flag(names::NOT_IDENTITY, true),
                        )
                    },
                )
            })
        })?;
        let track = &mut self.objects[own].xform;
        if track.animated.is_empty() {
            track.animated = vec![false; channels.len()];
            track.op_codes = codes;
            track.first_channels = channels;
        } else {
            let pairs = track.first_channels.iter().zip(&channels);
            for (animated, (first, now)) in track.animated.iter_mut().zip(pairs) {
                *animated |= first.to_bits() != now.to_bits();
            }
        }
        Ok(())
    }

    /// Writes the next sample of a mesh.
    ///
    /// # Errors
    ///
    /// As [`write_curves`](Self::write_curves).
    pub fn write_poly_mesh(&mut self, object: ObjectId, sample: &PolyMeshSample) -> Result<()> {
        let own = self.writable(object, ObjectKind::PolyMesh)?;
        self.checked(own, sample.check())?;
        let counts = self.signed(own, &sample.face_counts)?;
        let indices = self.signed(own, &sample.face_indices)?;
        self.write(own, names::GEOM_COMPOUND, |visit| {
            let mut result = visit_positions(visit, &sample.positions, GeomScope::Varying)?;
            if result.is_ok() {
                result = visit.array(names::FACE_INDICES, MetaData::new(), &indices)?;
            }
            if result.is_ok() {
                result = visit.array(names::FACE_COUNTS, MetaData::new(), &counts)?;
            }
            if let (Ok(()), Some(uvs)) = (&result, &sample.uvs) {
                result = visit.param(names::UVS, "vector", uvs)?;
            }
            if let (Ok(()), Some(normals)) = (&result, &sample.normals) {
                result = visit.param(names::NORMALS, "normal", normals)?;
            }
            Ok(result)
        })
    }

    /// Writes the next sample of a set of curves.
    ///
    /// The number of curves and positions can change between samples. Which optional arrays exist, their scopes and
    /// whether they are indexed cannot.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidSample`] if counts, indices or scopes contradict each other, cubic curves have no basis, the
    ///   curve type is [`VariableOrder`](crate::CurveType::VariableOrder), or an acyclic time sampling has no time left.
    /// - [`Error::LayoutChanged`] if the optional arrays differ from the first sample.
    /// - [`Error::WrongObject`] if `object` is not a set of curves of this archive.
    /// - [`Error::Io`] if the stream fails. Every later call then fails with [`Error::Poisoned`].
    ///
    /// After any error but the last, the archive is unchanged and can be written further.
    pub fn write_curves(&mut self, object: ObjectId, sample: &CurvesSample) -> Result<()> {
        let own = self.writable(object, ObjectKind::Curves)?;
        self.checked(own, sample.check())?;
        let counts = self.signed(own, &sample.vertex_counts)?;
        self.write(own, names::GEOM_COMPOUND, |visit| {
            let mut result = visit_positions(visit, &sample.positions, GeomScope::Vertex)?;
            if result.is_ok() {
                result = visit.array(names::CURVE_COUNTS, MetaData::new(), &counts)?;
            }
            if result.is_ok() {
                result = visit.scalar(
                    names::CURVE_BASIS_AND_TYPE,
                    MetaData::new(),
                    sample.basis_and_type(),
                )?;
            }
            if let (Ok(()), Some(widths)) = (&result, &sample.widths) {
                result = visit.param(names::CURVE_WIDTHS, "", widths)?;
            }
            if let (Ok(()), Some(uvs)) = (&result, &sample.uvs) {
                result = visit.param(names::UVS, "vector", uvs)?;
            }
            if let (Ok(()), Some(normals)) = (&result, &sample.normals) {
                result = visit.param(names::NORMALS, "normal", normals)?;
            }
            Ok(result)
        })
    }

    /// Writes the next sample of a point cloud.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidName`] or [`Error::DuplicateName`] for an attribute name, or the errors of
    /// [`write_curves`](Self::write_curves).
    pub fn write_points(&mut self, object: ObjectId, sample: &PointsSample) -> Result<()> {
        let own = self.writable(object, ObjectKind::Points)?;
        self.checked(own, sample.check())?;
        let mut taken = HashSet::new();
        for (name, _) in &sample.attributes {
            check_name(name)?;
            if !taken.insert(name) {
                return Err(Error::DuplicateName { name: name.clone() });
            }
        }
        self.write(own, names::GEOM_COMPOUND, |visit| {
            let mut result = visit_positions(visit, &sample.positions, GeomScope::Varying)?;
            if result.is_ok() {
                let ids = sample.ids.as_deref().unwrap_or_default();
                result = visit.array(names::POINT_IDS, scope_metadata(GeomScope::Varying, ""), ids)?;
            }
            if let (Ok(()), Some(velocities)) = (&result, &sample.velocities) {
                let metadata = scope_metadata(GeomScope::Varying, "vector");
                result = visit.array(names::VELOCITIES, metadata, velocities)?;
            }
            if let (Ok(()), Some(widths)) = (&result, &sample.widths) {
                result = visit.param(names::POINT_WIDTHS, "", widths)?;
            }
            visit
                .groups
                .push((names::ARB_GEOM_PARAMS.to_owned(), MetaData::new()));
            for (name, values) in &sample.attributes {
                if result.is_err() {
                    break;
                }
                result = match values {
                    AttributeValues::Float(param) => visit.param(name, "", param)?,
                    AttributeValues::Float2(param) => visit.param(name, "", param)?,
                    AttributeValues::Float3(param) => visit.param(name, "", param)?,
                };
            }
            visit.groups.pop();
            Ok(result)
        })
    }

    /// Completes the archive and returns the stream.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidSample`] if a mesh, a set of curves or a point cloud has no sample.
    /// - [`Error::Io`] or [`Error::Poisoned`] if the stream fails or failed before.
    pub fn finish(mut self) -> Result<W> {
        self.output.ogawa.ensure_usable()?;
        for index in 1..self.objects.len() {
            let object = &self.objects[index];
            if object.samples == 0 && object.kind != ObjectKind::Xform {
                return Err(self.invalid(index, "the object has no samples"));
            }
        }
        let version = self.output.ogawa.write_data(&[&ARCHIVE_VERSION.to_le_bytes()])?;
        let library = self.output.ogawa.write_data(&[&LIBRARY_VERSION.to_le_bytes()])?;
        let top = self.write_objects()?;
        let metadata = self
            .output
            .ogawa
            .write_data(&[self.metadata.serialize().as_bytes()])?;
        let mut samplings = Vec::new();
        for (sampling, max_samples) in &self.time_samplings {
            sampling.encode(*max_samples, &mut samplings)?;
        }
        let samplings = self.output.ogawa.write_data(&[&samplings])?;
        let dictionary = self.output.ogawa.write_data(&[&self.output.dictionary.encoded])?;
        let root = self
            .output
            .ogawa
            .write_group(&[version, library, top, metadata, samplings, dictionary])?;
        self.output.ogawa.finish(root)
    }

    /// Writes every object's records, children before parents, and returns the record of the top object.
    fn write_objects(&mut self) -> Result<Child> {
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); self.objects.len()];
        for (index, object) in self.objects.iter().enumerate().skip(1) {
            children[object.parent].push(index);
        }
        let mut written: Vec<Option<(Child, [u8; HIERARCHY_HASHES_LEN])>> = vec![None; self.objects.len()];
        for index in (0..self.objects.len()).rev() {
            let mut groups = Vec::with_capacity(children[index].len() + 2);
            groups.push(Child::EMPTY_GROUP);
            let mut headers = Vec::new();
            let mut identity = Vec::new();
            for &child in &children[index] {
                let object = &self.objects[child];
                encode_object_header(
                    &mut headers,
                    &mut self.output.dictionary,
                    &object.name,
                    &object.metadata,
                )?;
                if let Some((group, hashes)) = written[child].take() {
                    groups.push(group);
                    identity.extend_from_slice(&hashes);
                }
            }
            self.finish_xform(index)?;
            let (properties, properties_hash) = self.objects[index].fields.finish(&mut self.output)?;
            identity.extend_from_slice(&headers);
            let mut hashes = [0; HIERARCHY_HASHES_LEN];
            let (first, second) = hashes.split_at_mut(HIERARCHY_HASHES_LEN / 2);
            first.copy_from_slice(&properties_hash);
            second.copy_from_slice(&digest(&identity));
            let headers = self.output.ogawa.write_data(&[&headers, &hashes])?;
            groups[0] = properties;
            groups.push(headers);
            written[index] = Some((self.output.ogawa.write_group(&groups)?, hashes));
        }
        Ok(written[0].map_or(Child::EMPTY_GROUP, |(group, _)| group))
    }

    /// Adds the list of animated channels, which is known after the last sample.
    fn finish_xform(&mut self, index: usize) -> Result<()> {
        let animated: Vec<u32> = (0..)
            .zip(&self.objects[index].xform.animated)
            .filter_map(|(channel, &animated)| animated.then_some(channel))
            .collect();
        if animated.is_empty() {
            return Ok(());
        }
        self.time_samplings[0].1 = self.time_samplings[0].1.max(1);
        let fields = &mut self.objects[index].fields;
        fields.append(&mut self.output, names::ANIMATED_CHANNELS, &animated)
    }

    fn add(
        &mut self,
        parent: ObjectId,
        name: &str,
        time: TimeSamplingId,
        kind: ObjectKind,
        metadata: MetaData,
    ) -> Result<ObjectId> {
        self.output.ogawa.ensure_usable()?;
        check_name(name)?;
        let Some(above) = self.objects.get(parent.index()) else {
            return Err(Error::WrongObject {
                expected: "the parent",
            });
        };
        let depth = above.depth + 1;
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep { limit: MAX_DEPTH });
        }
        if time.0 as usize >= self.time_samplings.len() {
            return Err(Error::WrongObject {
                expected: "the time sampling",
            });
        }
        let id = u32::try_from(self.objects.len()).map_err(|_| Error::TooLarge {
            what: "the number of objects",
        })?;
        if !self.names.insert((parent.index(), name.to_owned())) {
            return Err(Error::DuplicateName {
                name: name.to_owned(),
            });
        }
        self.objects.push(Object {
            name: name.to_owned(),
            parent: parent.index(),
            depth,
            kind,
            metadata,
            time_sampling: time.0,
            samples: 0,
            fields: Fields::default(),
            xform: XformTrack::default(),
        });
        Ok(ObjectId(id))
    }

    /// The index of `object` if it is of `kind` and its time sampling has a time for another sample.
    fn writable(&self, object: ObjectId, kind: ObjectKind) -> Result<usize> {
        self.output.ogawa.ensure_usable()?;
        let index = object.index();
        let own = self
            .objects
            .get(index)
            .filter(|own| own.kind == kind)
            .ok_or(Error::WrongObject {
                expected: match kind {
                    ObjectKind::Xform => "a transform",
                    ObjectKind::PolyMesh => "a polygon mesh",
                    ObjectKind::Curves => "a set of curves",
                    _ => "a point cloud",
                },
            })?;
        let (sampling, _) = &self.time_samplings[own.time_sampling as usize];
        if sampling.time(own.samples).is_none() {
            return Err(self.invalid(index, "the acyclic time sampling has no time for another sample"));
        }
        Ok(index)
    }

    /// Compares the sample with the layout of the object, then writes it.
    fn write(
        &mut self,
        index: usize,
        compound: &str,
        fields: impl Fn(&mut Visit<'_, W>) -> Result<Result<(), Mismatch>>,
    ) -> Result<()> {
        let object = &mut self.objects[index];
        let (schema, base) = (
            object.metadata.get(names::SCHEMA_KEY),
            object.metadata.get(names::SCHEMA_BASE_KEY),
        );
        let metadata = MetaData::from_pairs(&[
            (names::SCHEMA_KEY, schema.unwrap_or_default()),
            (names::SCHEMA_BASE_KEY, base.unwrap_or_default()),
        ]);
        let group = (compound.to_owned(), metadata);
        let passes: &[Pass] = if object.fields.is_empty() {
            &[Pass::Write]
        } else {
            &[Pass::Check, Pass::Write]
        };
        for &pass in passes {
            let time = object.time_sampling;
            let mut visit = Visit::new(&mut self.output, &mut object.fields, pass, time, group.clone());
            let mismatch = fields(&mut visit)?.err().or_else(|| visit.unvisited());
            if let Some(property) = mismatch {
                return Err(self.layout_changed(index, property));
            }
        }
        object.samples += 1;
        let (_, max_samples) = &mut self.time_samplings[object.time_sampling as usize];
        *max_samples = (*max_samples).max(object.samples);
        Ok(())
    }

    /// `values` as the signed integers the format stores.
    fn signed(&self, index: usize, values: &[u32]) -> Result<Vec<i32>> {
        let signed: Option<Vec<i32>> = values.iter().map(|&value| i32::try_from(value).ok()).collect();
        signed.ok_or_else(|| self.invalid(index, "a count or index is above 2147483647"))
    }

    fn checked(&self, index: usize, check: Result<(), String>) -> Result<()> {
        check.map_err(|reason| Error::InvalidSample {
            object: self.path(index),
            reason,
        })
    }

    fn invalid(&self, index: usize, reason: &str) -> Error {
        Error::InvalidSample {
            object: self.path(index),
            reason: reason.to_owned(),
        }
    }

    fn layout_changed(&self, index: usize, property: String) -> Error {
        Error::LayoutChanged {
            object: self.path(index),
            property,
        }
    }

    fn path(&self, mut index: usize) -> String {
        let mut names = Vec::new();
        while index != 0 {
            names.push(self.objects[index].name.as_str());
            index = self.objects[index].parent;
        }
        names.iter().rev().flat_map(|name| ["/", name]).collect()
    }
}

/// Runs `next` if the fields before it fit the layout.
fn chain(
    result: Result<(), Mismatch>,
    next: impl FnOnce() -> Result<Result<(), Mismatch>>,
) -> Result<Result<(), Mismatch>> {
    match result {
        Ok(()) => next(),
        Err(mismatch) => Ok(Err(mismatch)),
    }
}

/// Positions and the box around them, which every geometry has.
fn visit_positions<W: Write + Seek>(
    visit: &mut Visit<'_, W>,
    positions: &[[f32; 3]],
    scope: GeomScope,
) -> Result<Result<(), Mismatch>> {
    let metadata = scope_metadata(scope, "point");
    chain(visit.array(names::POSITIONS, metadata, positions)?, || {
        let metadata = MetaData::from_pairs(&[("interpretation", "box")]);
        visit.scalar(names::SELF_BOUNDS, metadata, bounds(positions))
    })
}

/// A list of `len` numbers as one scalar element, or as an array when it exceeds the largest extent.
fn extent_or_array(pod: Pod, len: usize) -> ((DataType, bool), usize) {
    if len <= MAX_EXTENT {
        ((DataType::new(pod, len as u8), false), 1)
    } else {
        ((DataType::new(pod, 1), true), len)
    }
}

fn geometry_metadata(schema: &str) -> MetaData {
    MetaData::from_pairs(&[
        (names::SCHEMA_KEY, schema),
        (names::SCHEMA_BASE_KEY, names::GEOM_BASE),
        (
            names::SCHEMA_TITLE_KEY,
            &format!("{schema}:{}", names::GEOM_COMPOUND),
        ),
    ])
}

fn scope_metadata(scope: GeomScope, interpretation: &str) -> MetaData {
    MetaData::from_pairs(&[("geoScope", scope.code()), ("interpretation", interpretation)])
}

fn check_name(name: &str) -> Result<()> {
    let reason = if name.is_empty() {
        "it is empty"
    } else if name.contains('/') {
        "it contains '/'"
    } else {
        return Ok(());
    };
    Err(Error::InvalidName {
        name: name.to_owned(),
        reason,
    })
}
