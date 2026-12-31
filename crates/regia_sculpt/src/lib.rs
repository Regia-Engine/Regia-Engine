// SPDX-License-Identifier: MPL-2.0
//! CPU mesh sculpting with explicit, replayable stroke samples.
//!
//! # Getting started
//!
//! ```
//! use regia_sculpt::{Brush, Mesh, Sample, Sculpt};
//! let mut sculpt = Sculpt::new(Mesh::uv_sphere(24, 25, 1.0)?)?;
//! let before = sculpt.hash();
//! sculpt.begin(Brush::default())?;
//! sculpt.stroke(Sample {
//!     center: [0.0, 0.0, 1.0], normal: [0.0, 0.0, 1.0], pressure: 1.0,
//!     delta: [0.0; 3], world_per_pixel: 0.01,
//! })?;
//! sculpt.end()?;
//! assert_ne!(sculpt.hash(), before);
//! sculpt.undo()?;
//! assert_eq!(sculpt.hash(), before);
//! # Ok::<(), regia_sculpt::Error>(())
//! ```

mod brush;
mod bvh;
mod mesh;
mod multires;
mod remesh;
mod session;
mod topology;
mod undo;

pub use brush::{Brush, BrushKind, DetailSize, Falloff, Sample, Symmetry};
pub use mesh::Mesh;
pub use remesh::RemeshReport;
pub use session::{Sculpt, Stats, StrokeReport};

/// Maximum vertices in one sculpt mesh.
pub const MAX_VERTICES: usize = 1_000_000;
/// Maximum triangles in one sculpt mesh.
pub const MAX_TRIANGLES: usize = 2_000_000;

/// A rejected sculpt operation. Validation errors leave the session unchanged.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Error {
    /// A mesh, brush or sample contains an invalid value.
    #[error("invalid sculpt input: {0}")]
    InvalidInput(String),
    /// An operation would exceed a documented work or allocation limit.
    #[error("sculpt limit exceeded: {0}")]
    Limit(String),
    /// The operation is incompatible with the current stroke or level state.
    #[error("invalid sculpt state: {0}")]
    State(String),
    /// The mesh does not support the requested topology operation.
    #[error("unsupported sculpt topology: {0}")]
    Topology(String),
}

impl Error {
    /// Stable lowercase agent error code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "sculpt_invalid_input",
            Self::Limit(_) => "sculpt_limit",
            Self::State(_) => "sculpt_state",
            Self::Topology(_) => "sculpt_topology",
        }
    }
}
