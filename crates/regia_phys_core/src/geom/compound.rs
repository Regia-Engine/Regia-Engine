// SPDX-License-Identifier: MIT
// Portions ported from Box3D (https://github.com/erincatto/box3d, commit
// c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3), src/compound.c and compound mass/extent helpers of
// src/shape.c. SPDX-FileCopyrightText: 2025-2026 Erin Catto. SPDX-License-Identifier: MIT
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// ADR-14294. Mark: adapt. Ported: compound child storage, static child AABB tree, local-space
// AABB overlap query, compound AABB, mass/Steiner inertia aggregation, and extent calculation.
// Named adaptations: uses idiomatic Rust `Vec<CompoundChild>` and a deterministic top-down binary
// BVH instead of Box3D's pointer-offset blob and hash-table deduplication, keeping the build
// strictly deterministic with no hash iteration.

//! Compound collision shape: multiple child shapes with local transforms and a static BVH tree.

use crate::body::Material;
use crate::constants::{AABB_MARGIN_FRACTION, FLT_MAX, HUGE, MAX_AABB_MARGIN};
use crate::float::{det_max, det_min};
use crate::geom::shape::{MassData, Shape, ShapeKind};
use crate::geom::tri_source::test_bounds_overlap;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Mat3, Transform, Vec3, steiner};
use crate::narrow::hull::transform_aabb;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// Maximum number of child shapes allowed in one [`Compound`] (`B3_MAX_CHILD_SHAPES`).
pub const MAX_COMPOUND_CHILDREN: usize = 65_535;

/// Why [`Compound::new`] rejected its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompoundBuildError {
    /// A compound must contain at least one child shape.
    Empty,
    /// The child count exceeded [`MAX_COMPOUND_CHILDREN`].
    TooManyChildren,
    /// A child shape was a `Compound`, `HalfSpace`, or `HeightField` (not allowed as a child).
    UnsupportedChildKind,
    /// A child shape or its local transform had invalid or non-finite values.
    InvalidChild,
}

impl core::fmt::Display for CompoundBuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => f.write_str("compound shape must contain at least one child"),
            Self::TooManyChildren => f.write_str("compound shape exceeds maximum child count"),
            Self::UnsupportedChildKind => {
                f.write_str("compound child must be a sphere, capsule, hull, or mesh")
            }
            Self::InvalidChild => f.write_str("compound child shape or transform is invalid"),
        }
    }
}

impl std::error::Error for CompoundBuildError {}

/// One child shape inside a [`Compound`].
#[derive(Clone, Debug, PartialEq)]
pub struct CompoundChild {
    /// Child geometry in child-local coordinates (`Sphere`, `Capsule`, `Hull`, or `Mesh`).
    pub shape: Shape,
    /// Transform of the child inside the compound's local frame.
    pub transform: Transform,
    /// Optional per-child surface material override; falls back to the body's material when `None`.
    pub material: Option<Material>,
}

impl CompoundChild {
    /// Creates a child with the given shape and local transform, inheriting the body's material.
    pub fn new(shape: Shape, transform: Transform) -> Self {
        Self {
            shape,
            transform,
            material: None,
        }
    }

    /// Creates a child with an explicit material override.
    pub fn with_material(shape: Shape, transform: Transform, material: Material) -> Self {
        Self {
            shape,
            transform,
            material: Some(material),
        }
    }
}

/// Static binary BVH node over a [`Compound`]'s children.
#[derive(Clone, Copy, Debug, PartialEq)]
struct CompoundNode {
    bounds: Aabb,
    /// Left child node index, or leaf child index when `right < 0`.
    left: i32,
    /// Right child node index, or `-1` when this node is a leaf.
    right: i32,
}

/// A compound shape made of positioned child shapes and a deterministic static BVH over them.
#[derive(Clone, Debug, PartialEq)]
pub struct Compound {
    children: Vec<CompoundChild>,
    child_aabbs: Vec<Aabb>,
    nodes: Vec<CompoundNode>,
    bounds: Aabb,
}

impl Compound {
    /// Builds a [`Compound`] and its deterministic static child BVH.
    pub fn new(children: Vec<CompoundChild>) -> Result<Self, CompoundBuildError> {
        if children.is_empty() {
            return Err(CompoundBuildError::Empty);
        }
        if children.len() > MAX_COMPOUND_CHILDREN {
            return Err(CompoundBuildError::TooManyChildren);
        }

        let mut child_aabbs = Vec::with_capacity(children.len());
        let mut total_bounds = Aabb {
            lower: Vec3::new(FLT_MAX, FLT_MAX, FLT_MAX),
            upper: Vec3::new(-FLT_MAX, -FLT_MAX, -FLT_MAX),
        };

        for child in &children {
            match child.shape.kind() {
                ShapeKind::Sphere | ShapeKind::Capsule | ShapeKind::Hull | ShapeKind::Mesh => {}
                ShapeKind::HalfSpace | ShapeKind::HeightField | ShapeKind::Compound => {
                    return Err(CompoundBuildError::UnsupportedChildKind);
                }
            }
            if !child.shape.is_valid()
                || !child.transform.p.is_finite()
                || !child.transform.q.v.is_finite()
                || !child.transform.q.s.is_finite()
            {
                return Err(CompoundBuildError::InvalidChild);
            }

            let aabb = child.shape.compute_aabb(child.transform);
            total_bounds = union_aabb(total_bounds, aabb);
            child_aabbs.push(aabb);
        }

        let mut indices: Vec<usize> = (0..children.len()).collect();
        let mut nodes = Vec::with_capacity(2 * children.len());
        build_bvh(&child_aabbs, &mut indices, &mut nodes);

        Ok(Self {
            children,
            child_aabbs,
            nodes,
            bounds: total_bounds,
        })
    }

    /// All child shapes in index order.
    #[inline]
    pub fn children(&self) -> &[CompoundChild] {
        &self.children
    }

    /// Returns child `index`, or `None` if out of range.
    #[inline]
    pub fn child(&self, index: usize) -> Option<&CompoundChild> {
        self.children.get(index)
    }

    /// Local-space AABB of child `index` in the compound frame.
    #[inline]
    pub fn child_aabb(&self, index: usize) -> Option<Aabb> {
        self.child_aabbs.get(index).copied()
    }

    /// Overall local-space AABB of the compound.
    #[inline]
    pub fn bounds(&self) -> Aabb {
        self.bounds
    }

    /// True if any child is a static-only shape (such as a [`Shape::Mesh`]).
    pub fn has_static_only_child(&self) -> bool {
        self.children.iter().any(|c| matches!(c.shape, Shape::Mesh(_)))
    }

    /// Visits every child index whose local AABB overlaps `local_aabb`.
    pub fn visit_overlaps(&self, local_aabb: Aabb, visit: &mut dyn FnMut(usize) -> bool) {
        if self.nodes.is_empty() {
            return;
        }
        let mut stack = [0usize; 64];
        let mut top = 0usize;
        stack[top] = 0;
        top += 1;

        while top > 0 {
            top -= 1;
            let node = &self.nodes[stack[top]];
            if !test_bounds_overlap(
                node.bounds.lower,
                node.bounds.upper,
                local_aabb.lower,
                local_aabb.upper,
            ) {
                continue;
            }
            if node.right < 0 {
                if !visit(node.left as usize) {
                    return;
                }
            } else {
                // Push right first so left is popped first (deterministic DFS order).
                if top + 2 <= stack.len() {
                    stack[top] = node.right as usize;
                    top += 1;
                    stack[top] = node.left as usize;
                    top += 1;
                }
            }
        }
    }

    /// Returns all overlapping child indices in ascending order.
    pub fn overlapping_children(&self, local_aabb: Aabb) -> Vec<usize> {
        let mut out = Vec::new();
        self.overlapping_children_into(local_aabb, &mut out);
        out
    }

    /// [`Compound::overlapping_children`] into a reused buffer, replacing its contents.
    pub(crate) fn overlapping_children_into(&self, local_aabb: Aabb, out: &mut Vec<usize>) {
        out.clear();
        self.visit_overlaps(local_aabb, &mut |idx| {
            out.push(idx);
            true
        });
        out.sort_unstable();
    }

    /// World AABB at `xf` (`b3ComputeCompoundAABB`).
    pub fn compute_aabb(&self, xf: Transform) -> Aabb {
        transform_aabb(xf, self.bounds)
    }

    /// Fat-AABB margin of the compound.
    pub fn margin(&self) -> f32 {
        let mut max_margin = 0.0f32;
        for child in &self.children {
            let m = child.shape.margin();
            max_margin = det_max(max_margin, m);
        }
        det_min(MAX_AABB_MARGIN, det_max(max_margin, AABB_MARGIN_FRACTION * 0.0))
    }

    /// Smallest radius and per-axis reach from `local_center`.
    pub fn extent(&self, local_center: Vec3) -> (f32, Vec3) {
        let mut min_extent = HUGE;
        let mut max_extent = Vec3::ZERO;
        for (child, &aabb) in self.children.iter().zip(&self.child_aabbs) {
            let (child_min, _) = child.shape.extent(Vec3::ZERO);
            min_extent = det_min(min_extent, child_min);
            let lo = (aabb.lower - local_center).abs();
            let hi = (aabb.upper - local_center).abs();
            max_extent = max_extent.max(lo.max(hi));
        }
        (min_extent, max_extent)
    }

    /// Aggregate mass, center of mass, and central inertia at `density` using rotation + Steiner's
    /// parallel-axis theorem.
    pub fn mass_data(&self, density: f32) -> MassData {
        let mut total_mass = 0.0f32;
        let mut weighted_center = Vec3::ZERO;
        let mut child_masses = Vec::with_capacity(self.children.len());

        for child in &self.children {
            let md = child.shape.mass_data(density);
            let world_c = child.transform.apply(md.center);
            total_mass += md.mass;
            weighted_center += world_c.scale(md.mass);
            child_masses.push((md, world_c, child.transform.q));
        }

        if total_mass <= 0.0 {
            return MassData {
                mass: 0.0,
                center: Vec3::ZERO,
                inertia: Mat3::ZERO,
            };
        }

        let inv_mass = 1.0 / total_mass;
        let center = if inv_mass.is_finite() {
            weighted_center.scale(inv_mass)
        } else {
            // The inverse of a subnormal mass overflows; the quotients do not.
            Vec3::new(
                weighted_center.x / total_mass,
                weighted_center.y / total_mass,
                weighted_center.z / total_mass,
            )
        };
        let mut inertia = Mat3::ZERO;
        for (md, child_c, q) in child_masses {
            if md.mass <= 0.0 {
                continue;
            }
            let rot = q.to_matrix();
            let rotated = rot.mul_m(md.inertia.mul_m(rot.transpose()));
            let shifted = rotated.add_m(steiner(md.mass, child_c - center));
            inertia = inertia.add_m(shifted);
        }

        MassData {
            mass: total_mass,
            center,
            inertia,
        }
    }

    /// True when the compound has valid children and finite transforms.
    pub fn is_valid(&self) -> bool {
        !self.children.is_empty()
            && self.children.len() <= MAX_COMPOUND_CHILDREN
            && self.children.len() == self.child_aabbs.len()
            && self.children.iter().all(|c| {
                matches!(
                    c.shape.kind(),
                    ShapeKind::Sphere | ShapeKind::Capsule | ShapeKind::Hull | ShapeKind::Mesh
                ) && c.shape.is_valid()
                    && c.transform.p.is_finite()
                    && c.transform.q.v.is_finite()
                    && c.transform.q.s.is_finite()
            })
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.length(self.children.len());
        for child in &self.children {
            child.shape.save(w);
            child.transform.p.save(w);
            child.transform.q.v.save(w);
            w.f32(child.transform.q.s);
            match child.material {
                Some(m) => {
                    w.bool(true);
                    w.f32(m.friction);
                    w.f32(m.restitution);
                    w.f32(m.rolling_resistance);
                    m.tangent_velocity.save(w);
                }
                None => w.bool(false),
            }
        }
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let count = r.length()?;
        if count == 0 || count > MAX_COMPOUND_CHILDREN {
            return Err(DetStateError::bad_value(format_args!(
                "compound child count {count}"
            )));
        }
        let cap = count
            .min(r.remaining())
            .min(crate::state::PREALLOC_BYTES / core::mem::size_of::<CompoundChild>().max(1));
        let mut children = Vec::with_capacity(cap);
        for _ in 0..count {
            let shape = Shape::load_compound_child(r)?;
            let p = Vec3::load(r)?;
            let qv = Vec3::load(r)?;
            let qs = r.f32()?;
            let transform = Transform::new(p, crate::linalg::Quaternion::new(qv, qs));
            let has_mat = r.bool()?;
            let material = if has_mat {
                Some(Material {
                    friction: r.f32()?,
                    restitution: r.f32()?,
                    rolling_resistance: r.f32()?,
                    tangent_velocity: Vec3::load(r)?,
                })
            } else {
                None
            };
            children.push(CompoundChild {
                shape,
                transform,
                material,
            });
        }
        Self::new(children).map_err(|e| DetStateError::bad_value(format_args!("compound: {e}")))
    }
}

impl DetState for Compound {
    const STATE_TAG: [u8; 8] = *b"phcompnd";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        Compound::save(self, w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Compound::load(r)
    }
}

impl StateHash for Compound {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.children.len() as u64);
        for child in &self.children {
            child.shape.hash_into(mix);
            child.transform.hash_into(mix);
            match &child.material {
                Some(m) => {
                    mix.u64(1);
                    m.hash_into(mix);
                }
                None => mix.u64(0),
            }
        }
    }
}

#[inline]
fn union_aabb(a: Aabb, b: Aabb) -> Aabb {
    Aabb {
        lower: a.lower.min(b.lower),
        upper: a.upper.max(b.upper),
    }
}

/// Deterministic top-down median BVH builder over child AABBs.
fn build_bvh(child_aabbs: &[Aabb], indices: &mut [usize], nodes: &mut Vec<CompoundNode>) -> i32 {
    let node_index = nodes.len() as i32;
    if indices.len() == 1 {
        let child_idx = indices[0];
        nodes.push(CompoundNode {
            bounds: child_aabbs[child_idx],
            left: child_idx as i32,
            right: -1,
        });
        return node_index;
    }

    let mut bounds = child_aabbs[indices[0]];
    let mut centroid_min = (bounds.lower + bounds.upper).scale(0.5);
    let mut centroid_max = centroid_min;
    for &idx in &indices[1..] {
        let b = child_aabbs[idx];
        bounds = union_aabb(bounds, b);
        let c = (b.lower + b.upper).scale(0.5);
        centroid_min = centroid_min.min(c);
        centroid_max = centroid_max.max(c);
    }

    let extent = centroid_max - centroid_min;
    let axis = if extent.x >= extent.y && extent.x >= extent.z {
        0
    } else if extent.y >= extent.z {
        1
    } else {
        2
    };

    indices.sort_by(|&a, &b| {
        let ca = (child_aabbs[a].lower + child_aabbs[a].upper).scale(0.5);
        let cb = (child_aabbs[b].lower + child_aabbs[b].upper).scale(0.5);
        let va = match axis {
            0 => ca.x,
            1 => ca.y,
            _ => ca.z,
        };
        let vb = match axis {
            0 => cb.x,
            1 => cb.y,
            _ => cb.z,
        };
        va.total_cmp(&vb).then_with(|| a.cmp(&b))
    });

    let mid = indices.len() / 2;
    // Reserve slot for this interior node before recursing so root is at index 0.
    nodes.push(CompoundNode {
        bounds,
        left: -1,
        right: -1,
    });
    let (left_slice, right_slice) = indices.split_at_mut(mid);
    let left = build_bvh(child_aabbs, left_slice, nodes);
    let right = build_bvh(child_aabbs, right_slice, nodes);
    nodes[node_index as usize].left = left;
    nodes[node_index as usize].right = right;
    node_index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn l_shape_compound_mass_and_bvh_query() {
        let children = vec![
            CompoundChild::new(
                Shape::cuboid(0.5, 0.5, 0.5),
                Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
            ),
            CompoundChild::new(
                Shape::cuboid(0.5, 0.5, 0.5),
                Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            ),
            CompoundChild::new(
                Shape::cuboid(0.5, 0.5, 0.5),
                Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ),
        ];
        let compound = Compound::new(children).expect("valid L-shape");
        let md = compound.mass_data(1.0);
        // Three 1x1x1 cubes of density 1 => mass = 3.0, center = (1/3, 1/3, 0).
        assert!((md.mass - 3.0).abs() < 1e-5);
        assert!((md.center.x - 1.0 / 3.0).abs() < 1e-5);
        assert!((md.center.y - 1.0 / 3.0).abs() < 1e-5);
        assert!(md.center.z.abs() < 1e-5);

        let hits = compound.overlapping_children(Aabb {
            lower: Vec3::new(0.6, -0.4, -0.4),
            upper: Vec3::new(1.4, 0.4, 0.4),
        });
        assert_eq!(hits, vec![1]);
    }
}

#[cfg(test)]
mod tiny_mass_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn compound_mass_data_handles_subnormal_total_mass() {
        let compound = Compound::new(vec![CompoundChild::new(
            Shape::sphere(Vec3::ZERO, 1.0),
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
        )])
        .unwrap();
        let md = compound.mass_data(1.0e-40);
        assert!(md.center.is_finite(), "got {:?}", md.center);
        assert!((md.center.x - 1.0).abs() < 1e-5);
        assert!(md.inertia.cx.is_finite());
    }
}
