// SPDX-License-Identifier: MPL-2.0
//! Object handles and kinds, shared by the reader and the writer.

/// The deepest object nesting this crate writes, and the default limit when reading.
pub(crate) const MAX_DEPTH: usize = 1024;

/// Names an object of one archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObjectId(pub(crate) u32);

impl ObjectId {
    /// The unnamed top of every archive's hierarchy.
    pub const ROOT: ObjectId = ObjectId(0);

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// What an object holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObjectKind {
    /// The top of the hierarchy, or a plain object that only groups others.
    Group,
    /// A transform its children inherit.
    Xform,
    /// A polygon mesh.
    PolyMesh,
    /// A set of curves.
    Curves,
    /// A point cloud.
    Points,
    /// An object of a schema this crate does not read, such as a camera or a subdivision surface.
    Other,
}
