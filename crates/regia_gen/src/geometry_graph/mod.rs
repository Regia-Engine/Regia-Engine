// SPDX-License-Identifier: MPL-2.0
//! Typed procedural geometry graphs, deterministic evaluation and content-addressed caching.
//!
//! Graph assets are bounded, versioned JSON. Runtime values use the editable mesh kernel;
//! neither cooking nor evaluation requires editor code. See `docs/specs/geometry-nodes.md`.

mod evaluate;
mod model;
mod operations;
mod sample;

pub use evaluate::{Evaluation, Evaluator, Geometry, GeometryValue};
pub use model::{
    BooleanOp, FORMAT_VERSION, Field, Graph, GraphError, MAX_ASSET_BYTES, MAX_ELEMENTS, MAX_NODES, Node,
    NodeId, NodeOp, Socket, SocketType, migrate_json, schema_fingerprint,
};
