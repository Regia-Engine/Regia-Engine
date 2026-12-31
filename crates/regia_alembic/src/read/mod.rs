// SPDX-License-Identifier: MPL-2.0
//! The reading half of the crate.

mod archive;
mod headers;
mod ogawa;
mod tree;

pub use archive::{ArchiveReader, ReadLimits};
pub use tree::{Object, Property, PropertyKind};
