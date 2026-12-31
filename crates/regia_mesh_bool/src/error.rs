// SPDX-License-Identifier: MPL-2.0
//! Structured diagnostics at the mesh/backend boundary.

/// Location of a mesh that failed validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshLocation {
    /// An original input operand (zero based, including in a batch).
    Input(u32),
    /// Geometry produced by the backend.
    Output,
    /// A standalone `verify_closed` argument.
    Standalone,
}

/// Identifies an offending triangle and its application face ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaceId {
    /// Triangle index in the mesh being diagnosed.
    pub triangle: u32,
    /// Application face ID, or triangle index when IDs were not supplied.
    pub face: u32,
}

/// Classification of an invalid mesh feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshIssueKind {
    /// The optional source ID count differs from the triangle count.
    SourceCount,
    /// A count exceeds the backend's signed face/halfedge index range.
    IndexCapacity,
    /// Positions without any triangles do not describe the canonical empty solid.
    EmptyGeometry,
    /// A coordinate is NaN or infinite.
    NonFinite,
    /// Finite coordinates or derived products exceed the supported numeric range.
    NumericRange,
    /// A triangle references a nonexistent vertex.
    InvalidIndex,
    /// A triangle has coincident vertices or zero area.
    Degenerate,
    /// An edge has one incident face (an open boundary).
    OpenEdge,
    /// An edge has more than two incident faces.
    NonManifoldEdge,
    /// Two faces traverse their shared edge in the same direction.
    InconsistentWinding,
    /// Faces incident to a vertex form more than one topological fan.
    NonManifoldVertex,
    /// The total signed volume is zero or negative; a solid must face outward.
    NonPositiveVolume,
}

/// One invalid feature, with deterministic face and vertex identifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeshIssue {
    /// What failed.
    pub kind: MeshIssueKind,
    /// Incident faces, in ascending triangle order.
    pub faces: Vec<FaceId>,
    /// Offending vertices; edge issues hold their two sorted endpoint indices.
    pub vertices: Vec<u32>,
}

/// An operation refused invalid input or could not produce a validated result.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BoolError {
    /// The mesh failed the adapter's topology or numerical checks.
    #[error("invalid mesh at {location:?}: {issues:?}")]
    InvalidMesh {
        /// Input, output, or standalone validation.
        location: MeshLocation,
        /// All issues found in the failing validation phase.
        issues: Vec<MeshIssue>,
    },
    /// The backend rejected an input that passed the adapter's checks.
    #[error("operand {operand} construction failed: {message}; input faces: {faces:?}")]
    Construction {
        /// Original operand number (or zero for an accumulated batch result).
        operand: u32,
        /// Backend diagnostic.
        message: String,
        /// Faces involved in construction; the backend does not localize its error.
        faces: Vec<FaceId>,
    },
    /// The backend could not complete the operation.
    #[error("boolean kernel failed: {message}; input sources: {sources:?}")]
    Kernel {
        /// Backend diagnostic.
        message: String,
        /// Candidate input sources; the backend does not localize its error.
        sources: Vec<crate::FaceSource>,
    },
    /// Result triangle provenance was absent or outside the original operands.
    #[error("invalid provenance on output triangles {triangles:?}")]
    InvalidProvenance {
        /// Output triangle indices, in ascending order.
        triangles: Vec<u32>,
    },
    /// A backend result has an invalid structural count.
    #[error("invalid backend result: {message}")]
    InvalidResult {
        /// Structural invariant that failed.
        message: String,
    },
    /// A batch has too many operands for public source indices.
    #[error("batch has more than u32::MAX operands")]
    TooManyOperands,
}
