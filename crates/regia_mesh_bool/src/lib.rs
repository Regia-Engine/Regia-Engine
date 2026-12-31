// SPDX-License-Identifier: MPL-2.0
//! Validated triangle mesh booleans with original face provenance.
//!
//! ```
//! use regia_mesh_bool::{Mesh, BoolOp, boolean, verify_closed};
//! let positions = [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
//! let triangles = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
//! let mesh = Mesh { positions: &positions, triangles: &triangles, source_ids: None };
//! verify_closed(&mesh)?;
//! let removed = boolean(&mesh, &mesh, BoolOp::Difference)?;
//! assert!(removed.triangles.is_empty());
//! # Ok::<(), regia_mesh_bool::BoolError>(())
//! ```

/// Borrowed triangle mesh, counterclockwise when viewed from outside the solid.
#[derive(Clone, Copy, Debug, Default)]
pub struct Mesh<'a> {
    /// Cartesian vertex positions.
    pub positions: &'a [[f64; 3]],
    /// Indexed triangles.
    pub triangles: &'a [[u32; 3]],
    /// Optional application IDs, one per triangle; absent IDs use triangle indices.
    pub source_ids: Option<&'a [u32]>,
}

/// A solid set operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoolOp {
    /// Points inside either operand.
    Union,
    /// Points inside the first operand and outside the second.
    Difference,
    /// Points inside both operands.
    Intersection,
}

/// Original source of one result triangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaceSource {
    /// Input operand index, including the original index in a batch.
    pub operand: u32,
    /// Application face identifier, or original triangle index if absent.
    pub face: u32,
    /// Original input triangle index.
    pub triangle: u32,
}

/// Closed result with one source per triangle and ordered seam edges.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BoolResult {
    /// Cartesian output positions.
    pub positions: Vec<[f64; 3]>,
    /// Indexed output triangles.
    pub triangles: Vec<[u32; 3]>,
    /// Original source for each output triangle.
    pub sources: Vec<FaceSource>,
    /// Sorted vertex-index pairs whose incident triangles have different operands.
    pub seam_edges: Vec<[u32; 2]>,
}

impl BoolResult {
    /// Borrow the geometry for validation or another independent operation.
    /// Use `boolean_many` to retain original provenance across a batch.
    pub fn as_mesh(&self) -> Mesh<'_> {
        Mesh {
            positions: &self.positions,
            triangles: &self.triangles,
            source_ids: None,
        }
    }
}

mod adapter;
mod error;
mod validation;

pub use adapter::{boolean, boolean_many};
pub use error::{BoolError, FaceId, MeshIssue, MeshIssueKind, MeshLocation};
pub use validation::verify_closed;
