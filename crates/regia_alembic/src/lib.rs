// SPDX-License-Identifier: MPL-2.0
//! Reads and writes Alembic archives (`.abc` files in the Ogawa container) in safe Rust.
//!
//! The crate handles transforms, polygon meshes, curves and point clouds, each static or animated. It depends on no
//! other Regia crate, so tools outside the engine can use it alone.
//!
//! - [`ArchiveWriter`] writes objects and their samples to a file or any seekable stream.
//! - [`ArchiveReader`] reads the hierarchy when it opens a file and the samples on request. It accepts damaged files
//!   and returns an [`Error`] for them.
//!
//! ```
//! use std::io::Cursor;
//!
//! use regia_alembic::{
//!     ArchiveReader, ArchiveWriter, CurvesSample, GeomParam, GeomScope, ObjectId, TimeSampling,
//! };
//!
//! # fn main() -> regia_alembic::Result<()> {
//! let strand = |sway: f32| CurvesSample {
//!     positions: vec![[0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [sway, 2.0, 0.0]],
//!     vertex_counts: vec![3],
//!     widths: Some(GeomParam::new(GeomScope::Constant, vec![0.01])),
//!     ..CurvesSample::default()
//! };
//!
//! let mut archive = ArchiveWriter::new(Cursor::new(Vec::new()))?;
//! let time = archive.add_time_sampling(TimeSampling::uniform(1.0 / 24.0, 0.0)?)?;
//! let hair = archive.add_curves(ObjectId::ROOT, "hair", time)?;
//! archive.write_curves(hair, &strand(0.0))?;
//! archive.write_curves(hair, &strand(0.5))?;
//! let file = archive.finish()?;
//!
//! let mut archive = ArchiveReader::new(file)?;
//! let hair = archive.find("/hair").expect("the object was written");
//! assert_eq!(archive.read_curves(hair, 1)?, strand(0.5));
//! # Ok(())
//! # }
//! ```
//!
//! Not supported: HDF5 archives from before Alembic 1.5, subdivision surfaces, NURBS patches, cameras, lights,
//! materials, face sets and layered archives. The reader lists such objects as [`ObjectKind::Other`] with their raw
//! properties.

#![forbid(unsafe_code)]

mod element;
mod error;
mod format;
mod hash;
mod metadata;
mod object;
mod read;
mod sample;
mod time;
mod write;

pub use error::{Error, Result};
pub use format::{DataType, Pod};
pub use metadata::MetaData;
pub use object::{ObjectId, ObjectKind};
pub use read::{ArchiveReader, Object, Property, PropertyKind, ReadLimits};
pub use sample::{
    AttributeValues, CurveBasis, CurvePeriodicity, CurveType, CurvesSample, GeomParam, GeomScope,
    PointsSample, PolyMeshSample, XformOp, XformSample,
};
pub use time::{TimeSampling, TimeSamplingId};
pub use write::ArchiveWriter;
