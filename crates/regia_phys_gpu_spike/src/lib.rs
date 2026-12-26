// SPDX-License-Identifier: MPL-2.0
//! Bench-only linear BVH over moving spheres and boxes.
//!
//! The default build is a CPU radix tree (Karras, HPG 2012) with no dependencies.
//! The `gpu` feature adds a wgpu compute path that calls the existing radix sort in
//! `regia_vfx`. This crate is not a shipping engine API and no engine crate depends on it.
//! Spec 146, ADR-15690.

mod aabb;
mod lbvh;
mod morton;
mod scene;

pub use aabb::Aabb;
pub use lbvh::{PairError, brute_pairs, overlapping_pairs, tree_depth};
pub use morton::{morton_code, quantize_axis};
pub use scene::{DebrisBody, bounds_of, center_bounds, integrate_centers, scattered};

#[cfg(feature = "gpu")]
pub mod gpu;
