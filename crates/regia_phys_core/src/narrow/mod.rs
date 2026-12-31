// SPDX-License-Identifier: MPL-2.0

//! The narrowphase: exact contact geometry between two convex shapes, ported from Box3D.
//!
//! Every function runs in scalar f32 with no fused multiply-add and no host transcendental, in the
//! operation order of its Box3D original, so a manifold has the same bits on every target. The
//! square root goes through the [`crate::DetMath`] provider, which is the IEEE square root for
//! every provider. [`crate::Mode::Fast`] runs this same code.
//!
//! - [`vec_math`]: vector, quaternion and transform helpers over [`crate::linalg`]'s types, planes
//!   and segment distance.
//! - [`half_space`]: static half-space pairs.
//! - [`hull`]: shapes, and the half-edge convex hull the manifolds read.
//! - [`manifold`]: feature pairs, polygon clipping and the local manifold.
//! - [`distance`]: GJK distance, shape cast and time of impact.
//! - [`convex`]: sphere, capsule and hull pair manifolds.
//! - [`triangle`]: single-triangle narrowphase against sphere, capsule and hull.
//! - [`mesh_contact`]: multi-triangle contact generation, ghost filtering and clustering through
//!   [`crate::geom::tri_source::TriangleSource`].
//! - [`planar`]: planar (2D XY) narrowphase manifolds for convex, half-space, and static outline
//!   pairs (ADR-15433).

pub mod convex;
pub mod distance;
pub mod half_space;
pub mod hull;
pub mod manifold;
pub mod mesh_contact;
pub mod planar;
pub mod triangle;
pub mod vec_math;
pub mod wide;

pub use hull::{Capsule, Hull, Sphere};
pub use manifold::LocalManifold;
