// SPDX-License-Identifier: MPL-2.0
//! Collision shapes, orientation helpers, world AABB bounds, the deterministic hull registry, and
//! the temporary `ConvexPart -> Hull` adapter for the solver narrowphase.
//!
//! The plain-data collider types ([`Basis3`], [`BasisPose`], [`Collider`], [`ColliderShape`]) live
//! in [`crate::types`] and are re-exported here without duplication.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::geom::hull::greedy_hull;
use crate::geom::{CollisionModel, ConvexPart, DecodeError, EncodeError, HullParams, MAGIC};
use crate::linalg::{Mat3, Vec3};
use crate::narrow::hull::{Hull, HullBuildError};
use crate::snap;

pub use crate::types::{Basis3, BasisPose, Collider, ColliderShape, DEFAULT_MASS};

/// Rotate a model-frame vector `v` into world axes using `rotation` (`right * x + up * y + front * z`,
/// summed left to right).
#[inline]
#[must_use]
pub fn rotate(rotation: &Basis3, v: [f32; 3]) -> Vec3 {
    (rotation.right.scale(v[0]) + rotation.up.scale(v[1])) + rotation.front.scale(v[2])
}

/// Convert a column-major [`Mat3`] into a [`Basis3`].
#[inline]
#[must_use]
pub const fn basis_from_mat3(m: Mat3) -> Basis3 {
    Basis3 {
        right: m.cx,
        up: m.cy,
        front: m.cz,
    }
}

/// Convert a [`Basis3`] into a column-major [`Mat3`].
#[inline]
#[must_use]
pub const fn mat3_from_basis(b: Basis3) -> Mat3 {
    Mat3 {
        cx: b.right,
        cy: b.up,
        cz: b.front,
    }
}

/// World-space axis-aligned bounding box `(lo, hi)` of `shape` at `position` with orientation
/// `rotation`.
#[must_use]
pub fn bounds_of(position: Vec3, rotation: &Basis3, shape: ColliderShape) -> ([f32; 3], [f32; 3]) {
    match shape {
        ColliderShape::None => ([0.0; 3], [0.0; 3]),
        ColliderShape::Sphere { radius } => (
            [position.x - radius, position.y - radius, position.z - radius],
            [position.x + radius, position.y + radius, position.z + radius],
        ),
        ColliderShape::Box { centre, half } => {
            let axes = [rotation.right, rotation.up, rotation.front];
            let mut c = [position.x, position.y, position.z];
            let mut ext = [0.0f32; 3];
            for (k, axis) in axes.iter().enumerate() {
                c[0] += axis.x * centre[k];
                c[1] += axis.y * centre[k];
                c[2] += axis.z * centre[k];
                ext[0] += axis.x.abs() * half[k];
                ext[1] += axis.y.abs() * half[k];
                ext[2] += axis.z.abs() * half[k];
            }
            (
                [c[0] - ext[0], c[1] - ext[1], c[2] - ext[2]],
                [c[0] + ext[0], c[1] + ext[1], c[2] + ext[2]],
            )
        }
        ColliderShape::Hull { centre, radius, .. } => {
            let c = position + rotate(rotation, centre);
            (
                [c.x - radius, c.y - radius, c.z - radius],
                [c.x + radius, c.y + radius, c.z + radius],
            )
        }
    }
}

/// Static class-keyed registry of multi-part convex [`CollisionModel`] volumes.
///
/// Keys are normalized to ASCII lowercase and stored in a `BTreeMap`, so iteration order and
/// [`Self::fingerprint`] are deterministic and independent of registration order.
#[derive(Clone, Debug, Default)]
pub struct HullRegistry {
    hulls: BTreeMap<String, Arc<CollisionModel>>,
}

impl HullRegistry {
    /// An empty hull registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up the [`CollisionModel`] registered under `key` (ASCII case-insensitive).
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&CollisionModel> {
        self.get_arc(key).map(Arc::as_ref)
    }

    /// Look up the shared `Arc<CollisionModel>` registered under `key` (ASCII case-insensitive).
    #[must_use]
    pub fn get_arc(&self, key: &str) -> Option<&Arc<CollisionModel>> {
        if key.bytes().all(|b| !b.is_ascii_uppercase()) {
            self.hulls.get(key)
        } else {
            self.hulls.get(&key.to_ascii_lowercase())
        }
    }

    /// Register (or replace) `model` under `key` (stored ASCII-lowercased), returning any previous
    /// model for that key.
    pub fn register(&mut self, key: &str, model: CollisionModel) -> Option<Arc<CollisionModel>> {
        self.hulls.insert(key.to_ascii_lowercase(), Arc::new(model))
    }

    /// Decode a canonical (`RGCOLM01`) binary collision model from `bytes` and register it under
    /// `key` (ASCII-lowercased), returning any previous model for that key.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] when `bytes` is not a valid canonical collision model.
    pub fn import_canonical(
        &mut self,
        key: &str,
        bytes: &[u8],
    ) -> Result<Option<Arc<CollisionModel>>, DecodeError> {
        self.import_with_magic(key, bytes, MAGIC)
    }

    /// Decode a per-part binary collision model whose 8-byte header matches `expected_magic` and
    /// register it under `key` (ASCII-lowercased), returning any previous model for that key.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] when `bytes` does not match `expected_magic` or fails validation.
    pub fn import_with_magic(
        &mut self,
        key: &str,
        bytes: &[u8],
        expected_magic: &[u8; 8],
    ) -> Result<Option<Arc<CollisionModel>>, DecodeError> {
        let model = CollisionModel::decode_with_magic(bytes, expected_magic)?;
        Ok(self.register(key, model))
    }

    /// Build a per-part [`CollisionModel`] from named point sets using `params`, register it under
    /// `key` (ASCII-lowercased), and return the stored `Arc<CollisionModel>`. Returns `None` when
    /// no part produces a valid convex hull.
    pub fn import_part_points(
        &mut self,
        key: &str,
        parts: &[(&str, &[[f32; 3]])],
        params: &HullParams,
    ) -> Option<Arc<CollisionModel>> {
        let model = Arc::new(CollisionModel::from_part_points(parts, params)?);
        let key_lower = key.to_ascii_lowercase();
        self.hulls.insert(key_lower, Arc::clone(&model));
        Some(model)
    }

    /// Remove and return the model registered under `key` (ASCII case-insensitive).
    pub fn remove(&mut self, key: &str) -> Option<Arc<CollisionModel>> {
        self.hulls.remove(&key.to_ascii_lowercase())
    }

    /// Remove all registered models.
    pub fn clear(&mut self) {
        self.hulls.clear();
    }

    /// Number of registered models.
    #[must_use]
    pub fn len(&self) -> usize {
        self.hulls.len()
    }

    /// Whether no models are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hulls.is_empty()
    }

    /// Registered keys in ascending lexicographic order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.hulls.keys().map(String::as_str)
    }

    /// FNV-1a 64-bit hash over every key and its model's canonical fingerprint in ascending key
    /// order; `Ok(0)` when the registry is empty.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if any registered model cannot be canonically encoded.
    pub fn fingerprint(&self) -> Result<u64, EncodeError> {
        if self.hulls.is_empty() {
            return Ok(0);
        }
        let mut bytes = Vec::new();
        for (key, hull) in &self.hulls {
            bytes.extend_from_slice(key.as_bytes());
            bytes.push(0);
            bytes.extend_from_slice(&hull.fingerprint()?.to_le_bytes());
        }
        Ok(snap::fnv1a(&bytes))
    }
}

/// Convert a cooked [`ConvexPart`] into a half-edge solver [`Hull`] for use with the solver
/// narrowphase.
///
/// Rebuilds the closed outward-wound triangle hull from `part.vertices` via [`greedy_hull`] and
/// constructs the half-edge representation via [`Hull::from_triangles`].
///
/// # Errors
///
/// Returns [`HullBuildError::BadTopology`] when `part.vertices` do not span a closed 3D convex
/// volume, or [`HullBuildError::TooLarge`] when the resulting hull exceeds the solver's `u8` index
/// limits.
// owed: D2 ConvexPart -> Hull
pub fn convex_part_to_solver_hull(part: &ConvexPart) -> Result<Hull, HullBuildError> {
    if part.vertices.len() < 4 {
        return Err(HullBuildError::BadTopology);
    }
    let pts64: Vec<[f64; 3]> = part
        .vertices
        .iter()
        .map(|p| [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])])
        .collect();
    let (tri_hull, _) = greedy_hull(&pts64, pts64.len(), 0.0).map_err(|_| HullBuildError::BadTopology)?;
    let points: Vec<Vec3> = tri_hull
        .vertices
        .iter()
        .map(|v| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32))
        .collect();
    let triangles: Vec<[u32; 3]> = tri_hull
        .faces
        .iter()
        .map(|f| [f[0] as u32, f[1] as u32, f[2] as u32])
        .collect();
    Hull::from_triangles(&points, &triangles)
}
