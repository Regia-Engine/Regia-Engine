// SPDX-License-Identifier: MPL-2.0
//! Protocol core of the agent server: the wire types, the method schema and contracts, error codes,
//! permissions, path confinement, jobs, extensions and the `scene.*` reflection helpers.
//!
//! `regia_agent` re-exports the public modules under their own names and holds the dispatcher and the
//! method handlers; use that crate. Items marked `doc(hidden)` are shared with its handlers only.

#[allow(missing_docs)]
pub mod closest;
pub mod confined_fs;
pub mod contract;
pub mod error_codes;
#[allow(missing_docs)]
pub mod error_explanations;
pub mod extension;
#[allow(missing_docs)]
pub mod golden_paths;
#[allow(missing_docs)]
pub mod image;
pub mod jobs;
#[allow(missing_docs)]
pub mod jpeg;
pub mod json_depth;
#[allow(missing_docs)]
pub mod kinds;
#[allow(missing_docs)]
pub mod method_limits;
#[allow(missing_docs)]
pub mod owner_only;
#[allow(missing_docs)]
pub mod param_shapes;
#[allow(missing_docs)]
pub mod params;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[allow(missing_docs)]
pub mod path_testing;
pub mod protocol;
#[allow(missing_docs)]
pub mod render_out_values;
pub mod req_path;
#[allow(missing_docs)]
pub mod result_schema;
#[allow(missing_docs)]
pub mod safety;
#[allow(missing_docs)]
pub mod scene;
pub mod schema;
#[allow(missing_docs)]
pub mod settings;
