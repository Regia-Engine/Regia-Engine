// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/shape.c (`b3ComputeShapeAABB`, `b3ComputeShapeMargin`, `b3ComputeShapeExtent`,
// `b3ComputeShapeMass`) and src/hull.c (`b3ComputeHullMass`, `b3ComputeHullExtent`), MIT licence.
// The half-space kind is not in the source; it follows the same frame conventions.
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

//! The one collision shape of the solver: sphere, capsule, convex hull (boxes included) and the
//! static half-space.
//!
//! Every shape is in its body's frame. A box is a [`Hull`] built by [`Hull::make_box`] or
//! [`Hull::make_cube`]. The kind order is the narrowphase pair order: the higher kind is a contact's
//! shape A, so a half-space is always shape A and a sphere is shape A only against a sphere.

use crate::constants::{AABB_MARGIN_FRACTION, HUGE, MAX_AABB_MARGIN};
use crate::float::det_min;
use crate::geom::compound::{Compound, CompoundBuildError, CompoundChild};
use crate::geom::mesh::Mesh;
use crate::geom::model::{CollisionModel, ConvexPart};
use crate::geom::tri_source::{HeightField, TriangleSource};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Aabb, Mat3, Transform, Vec3, sqrt};
use crate::narrow::hull::{
    Capsule, Hull, HullBuildError, HullFace, HullHalfEdge, HullVertex, MAX_HULL_FACES, MAX_HULL_HALF_EDGES,
    MAX_HULL_VERTICES, Sphere, transform_aabb,
};
use crate::narrow::vec_math::Plane;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// The mass, center and central inertia of a shape (Box3D's `b3MassData`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MassData {
    /// Mass in kg.
    pub mass: f32,
    /// Center of mass in body coordinates.
    pub center: Vec3,
    /// Inertia about the center of mass, in body axes.
    pub inertia: Mat3,
}

/// The kind of a [`Shape`], in narrowphase pair order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShapeKind {
    /// A sphere.
    Sphere = 0,
    /// A capsule.
    Capsule = 1,
    /// A convex hull.
    Hull = 2,
    /// A half-space.
    HalfSpace = 3,
    /// A static triangle mesh.
    Mesh = 4,
    /// A static height field backed by a [`crate::geom::height::HeightGrid`].
    HeightField = 5,
    /// A compound of positioned child shapes.
    Compound = 6,
}

impl ShapeKind {
    /// The number of kinds: the side of the narrowphase pair table.
    pub const COUNT: usize = 7;

    /// The table index.
    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }
}

/// Why converting a [`CollisionModel`] to a [`Shape`] failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionModelShapeError {
    /// The model has no parts.
    Empty,
    /// Part `part_index` could not be converted into a runtime half-edge [`Hull`].
    Hull {
        /// Zero-based index of the failing part in [`CollisionModel::parts`].
        part_index: usize,
        /// Underlying hull build failure.
        error: HullBuildError,
    },
    /// Assembling the multi-part [`Compound`] failed.
    Compound(CompoundBuildError),
}

impl core::fmt::Display for CollisionModelShapeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => f.write_str("collision model has no parts"),
            Self::Hull { part_index, error } => {
                write!(f, "collision model part {part_index}: {error}")
            }
            Self::Compound(err) => write!(f, "collision model compound: {err}"),
        }
    }
}

impl std::error::Error for CollisionModelShapeError {}

/// A collision shape in body coordinates.
#[derive(Clone, Debug, PartialEq)]
#[allow(
    clippy::large_enum_variant,
    reason = "ADR-16934: hulls and height fields stay inline, so contacts and queries read them without a pointer hop"
)]
pub enum Shape {
    /// A sphere.
    Sphere(Sphere),
    /// The points within a radius of a segment.
    Capsule(Capsule),
    /// A half-edge convex hull; boxes are hulls.
    Hull(Hull),
    /// The half-space `dot(normal, p) <= offset`. Static or kinematic bodies only.
    HalfSpace(Plane),
    /// A static triangle mesh with a deterministic BVH and edge-angle adjacency.
    Mesh(Mesh),
    /// A static height field over the crate's height grid.
    HeightField(HeightField),
    /// A compound shape made of positioned child shapes with a static child BVH.
    Compound(Compound),
}

impl Shape {
    /// A sphere at `center`.
    pub fn sphere(center: Vec3, radius: f32) -> Self {
        Self::Sphere(Sphere { center, radius })
    }

    /// A capsule around the segment `center1`-`center2`.
    pub fn capsule(center1: Vec3, center2: Vec3, radius: f32) -> Self {
        Self::Capsule(Capsule {
            center1,
            center2,
            radius,
        })
    }

    /// A box with half widths `hx`, `hy`, `hz` centered on the body origin.
    pub fn cuboid(hx: f32, hy: f32, hz: f32) -> Self {
        Self::Hull(Hull::make_box(hx, hy, hz))
    }

    /// The half-space below the plane through `normal * offset` with unit `normal`.
    pub fn half_space(normal: Vec3, offset: f32) -> Self {
        Self::HalfSpace(Plane { normal, offset })
    }

    /// A static triangle mesh shape.
    pub fn mesh(mesh: Mesh) -> Self {
        Self::Mesh(mesh)
    }

    /// A static height-field shape.
    pub fn height_field(height_field: HeightField) -> Self {
        Self::HeightField(height_field)
    }

    /// A compound shape.
    pub fn compound(compound: Compound) -> Self {
        Self::Compound(compound)
    }

    /// Convert one authored [`ConvexPart`] into a runtime [`Shape::Hull`].
    ///
    /// # Errors
    ///
    /// Returns [`HullBuildError`] when the part's vertices do not form a valid closed convex hull
    /// within the runtime half-edge limits.
    pub fn from_convex_part(part: &ConvexPart) -> Result<Self, HullBuildError> {
        Hull::from_convex_part(part).map(Self::Hull)
    }

    /// Convert a [`CollisionModel`] into one [`Shape`]: a single-part model becomes [`Shape::Hull`],
    /// and a multi-part model becomes [`Shape::Compound`] with each part at [`Transform::IDENTITY`].
    ///
    /// # Errors
    ///
    /// Returns [`CollisionModelShapeError`] if the model is empty or any part cannot be converted.
    pub fn from_collision_model(model: &CollisionModel) -> Result<Self, CollisionModelShapeError> {
        match model.parts.as_slice() {
            [] => Err(CollisionModelShapeError::Empty),
            [only] => Hull::from_convex_part(only)
                .map(Self::Hull)
                .map_err(|error| CollisionModelShapeError::Hull { part_index: 0, error }),
            parts => {
                let mut children = Vec::with_capacity(parts.len());
                for (part_index, part) in parts.iter().enumerate() {
                    let hull = Hull::from_convex_part(part)
                        .map_err(|error| CollisionModelShapeError::Hull { part_index, error })?;
                    children.push(CompoundChild::new(Self::Hull(hull), Transform::IDENTITY));
                }
                Compound::new(children)
                    .map(Self::Compound)
                    .map_err(CollisionModelShapeError::Compound)
            }
        }
    }

    /// The kind.
    #[inline]
    pub fn kind(&self) -> ShapeKind {
        match self {
            Self::Sphere(_) => ShapeKind::Sphere,
            Self::Capsule(_) => ShapeKind::Capsule,
            Self::Hull(_) => ShapeKind::Hull,
            Self::HalfSpace(_) => ShapeKind::HalfSpace,
            Self::Mesh(_) => ShapeKind::Mesh,
            Self::HeightField(_) => ShapeKind::HeightField,
            Self::Compound(_) => ShapeKind::Compound,
        }
    }

    /// The radius rolling resistance scales by (`radiusA`/`radiusB` of `b3UpdateConvexContact`):
    /// a quarter of a hull's inner radius, zero for non-convex shapes.
    pub fn rolling_radius(&self) -> f32 {
        match self {
            Self::Sphere(s) => s.radius,
            Self::Capsule(c) => c.radius,
            Self::Hull(h) => 0.25 * h.inner_radius,
            Self::HalfSpace(_) | Self::Mesh(_) | Self::HeightField(_) | Self::Compound(_) => 0.0,
        }
    }

    /// The world AABB at `xf` (Box3D's `b3ComputeShapeAABB`). A half-space gets a slab `HUGE` wide
    /// around the transformed origin, which covers every finite scene.
    pub fn compute_aabb(&self, xf: Transform) -> Aabb {
        match self {
            Self::Sphere(s) => {
                let c = xf.apply(s.center);
                let e = Vec3::new(s.radius, s.radius, s.radius);
                Aabb {
                    lower: c - e,
                    upper: c + e,
                }
            }
            Self::Capsule(c) => {
                let a = xf.apply(c.center1);
                let b = xf.apply(c.center2);
                let e = Vec3::new(c.radius, c.radius, c.radius);
                Aabb {
                    lower: a.min(b) - e,
                    upper: a.max(b) + e,
                }
            }
            Self::Hull(h) => transform_aabb(xf, h.aabb),
            Self::HalfSpace(_) => {
                let e = Vec3::new(HUGE, HUGE, HUGE);
                Aabb {
                    lower: xf.p - e,
                    upper: xf.p + e,
                }
            }
            Self::Mesh(m) => m.compute_aabb(xf),
            Self::HeightField(hf) => transform_aabb(xf, hf.bounds()),
            Self::Compound(c) => c.compute_aabb(xf),
        }
    }

    /// Box3D's `b3ComputeShapeMargin`: the fat-AABB margin of a moving shape.
    pub fn margin(&self) -> f32 {
        let margin = match self {
            Self::Sphere(s) => s.radius,
            Self::Capsule(c) => 0.5 * c.center2.distance(c.center1) + c.radius,
            Self::Hull(h) => {
                let mut max_extent_sqr = 0.0f32;
                for &p in &h.points {
                    let d = p - h.center;
                    let dist_sqr = d.dot(d);
                    max_extent_sqr = if max_extent_sqr < dist_sqr {
                        dist_sqr
                    } else {
                        max_extent_sqr
                    };
                }
                sqrt(max_extent_sqr)
            }
            Self::HalfSpace(_) | Self::Mesh(_) | Self::HeightField(_) => return MAX_AABB_MARGIN,
            Self::Compound(c) => return c.margin(),
        };
        det_min(MAX_AABB_MARGIN, AABB_MARGIN_FRACTION * margin)
    }

    /// Box3D's `b3ComputeShapeExtent`: the smallest radius and the per-axis reach of the shape from
    /// `local_center`. Static-only shapes have no finite dynamic reach; their minimum is unbounded.
    pub fn extent(&self, local_center: Vec3) -> (f32, Vec3) {
        match self {
            Self::Sphere(s) => {
                let d = (s.center - local_center).abs();
                (s.radius, d + Vec3::new(s.radius, s.radius, s.radius))
            }
            Self::Capsule(c) => {
                let d = (c.center1 - local_center)
                    .abs()
                    .max((c.center2 - local_center).abs());
                (c.radius, d + Vec3::new(c.radius, c.radius, c.radius))
            }
            Self::Hull(h) => {
                // `b3ComputeHullExtent`.
                let mut max_extent = Vec3::ZERO;
                for &p in &h.points {
                    max_extent = max_extent.max((p - local_center).abs());
                }
                (h.inner_radius, max_extent)
            }
            Self::HalfSpace(_) | Self::Mesh(_) | Self::HeightField(_) => (HUGE, Vec3::ZERO),
            Self::Compound(c) => c.extent(local_center),
        }
    }

    /// The mass properties at `density` (Box3D's `b3ComputeShapeMass`). Static-only shapes have none.
    pub fn mass_data(&self, density: f32) -> MassData {
        match self {
            Self::Sphere(s) => sphere_mass(s.center, s.radius, density),
            Self::Capsule(c) => capsule_mass(c.center1, c.center2, c.radius, density),
            // `b3ComputeHullMass`.
            Self::Hull(h) => MassData {
                mass: density * h.volume,
                center: h.center,
                inertia: h.central_inertia.scale(density),
            },
            Self::HalfSpace(_) | Self::Mesh(_) | Self::HeightField(_) => MassData {
                mass: 0.0,
                center: Vec3::ZERO,
                inertia: Mat3::ZERO,
            },
            Self::Compound(c) => c.mass_data(density),
        }
    }

    /// Whether every number is finite and the shape is valid for simulation.
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Sphere(s) => s.center.is_finite() && s.radius.is_finite() && s.radius > 0.0,
            Self::Capsule(c) => {
                c.center1.is_finite() && c.center2.is_finite() && c.radius.is_finite() && c.radius > 0.0
            }
            Self::Hull(h) => {
                h.points.iter().all(|p| p.is_finite())
                    && h.volume.is_finite()
                    && h.volume > 0.0
                    && h.inner_radius.is_finite()
                    && h.inner_radius > 0.0
                    && hull_topology_ok(h)
            }
            Self::HalfSpace(p) => {
                p.normal.is_finite() && p.offset.is_finite() && (p.normal.dot(p.normal) - 1.0).abs() <= 1.0e-4
            }
            Self::Mesh(m) => m.is_valid(),
            Self::HeightField(hf) => hf.is_valid(),
            Self::Compound(c) => c.is_valid(),
        }
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.u32(self.kind() as u32);
        match self {
            Self::Sphere(Sphere { center, radius }) => {
                center.save(w);
                w.f32(*radius);
            }
            Self::Capsule(Capsule {
                center1,
                center2,
                radius,
            }) => {
                center1.save(w);
                center2.save(w);
                w.f32(*radius);
            }
            Self::Hull(h) => save_hull(h, w),
            Self::HalfSpace(Plane { normal, offset }) => {
                normal.save(w);
                w.f32(*offset);
            }
            Self::Mesh(m) => DetState::save(m, w),
            Self::HeightField(hf) => DetState::save(hf, w),
            Self::Compound(c) => c.save(w),
        }
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(match r.u32()? {
            0 => Self::Sphere(Sphere {
                center: Vec3::load(r)?,
                radius: r.f32()?,
            }),
            1 => Self::Capsule(Capsule {
                center1: Vec3::load(r)?,
                center2: Vec3::load(r)?,
                radius: r.f32()?,
            }),
            2 => Self::Hull(load_hull(r)?),
            3 => Self::HalfSpace(Plane {
                normal: Vec3::load(r)?,
                offset: r.f32()?,
            }),
            4 => Self::Mesh(<Mesh as DetState>::load(r)?),
            5 => Self::HeightField(<HeightField as DetState>::load(r)?),
            6 => Self::Compound(Compound::load(r)?),
            k => return Err(DetStateError::bad_value(format_args!("shape kind {k}"))),
        })
    }

    /// Decode a child shape inside a [`Compound`]. Rejects nested compounds and disallowed
    /// static-only shapes directly on the kind tag so hostile input cannot recurse.
    pub(crate) fn load_compound_child(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(match r.u32()? {
            0 => Self::Sphere(Sphere {
                center: Vec3::load(r)?,
                radius: r.f32()?,
            }),
            1 => Self::Capsule(Capsule {
                center1: Vec3::load(r)?,
                center2: Vec3::load(r)?,
                radius: r.f32()?,
            }),
            2 => Self::Hull(load_hull(r)?),
            4 => Self::Mesh(<Mesh as DetState>::load(r)?),
            k => {
                return Err(DetStateError::bad_value(format_args!(
                    "compound child shape kind {k}"
                )));
            }
        })
    }
}

impl DetState for Shape {
    const STATE_TAG: [u8; 8] = *b"phshape0";
    const STATE_VERSION: u32 = 2;

    fn save(&self, w: &mut DetWriter) {
        Shape::save(self, w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Shape::load(r)
    }
}

impl StateHash for Shape {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(self.kind() as u64);
        match self {
            Self::Sphere(Sphere { center, radius }) => {
                center.hash_into(mix);
                mix.f32(*radius);
            }
            Self::Capsule(Capsule {
                center1,
                center2,
                radius,
            }) => {
                center1.hash_into(mix);
                center2.hash_into(mix);
                mix.f32(*radius);
            }
            Self::Hull(h) => hash_hull(h, mix),
            Self::HalfSpace(Plane { normal, offset }) => {
                normal.hash_into(mix);
                mix.f32(*offset);
            }
            Self::Mesh(m) => m.hash_into(mix),
            Self::HeightField(hf) => hf.hash_into(mix),
            Self::Compound(c) => c.hash_into(mix),
        }
    }
}

/// Box3D's `b3ComputeSphereMass`.
pub fn sphere_mass(center: Vec3, radius: f32, density: f32) -> MassData {
    let volume = 4.0 / 3.0 * crate::constants::PI * radius * radius * radius;
    let mass = volume * density;
    let ixx = 0.4 * mass * radius * radius;
    MassData {
        mass,
        center,
        inertia: Mat3::diagonal(ixx, ixx, ixx),
    }
}

/// Box3D's `b3CylinderInertia` for a cylinder along y.
fn cylinder_inertia(mass: f32, radius: f32, height: f32) -> Mat3 {
    let ixx = mass * (3.0 * radius * radius + height * height) / 12.0;
    let iyy = 0.5 * mass * radius * radius;
    Mat3::diagonal(ixx, iyy, ixx)
}

/// Box3D's `b3ComputeCapsuleMass`: a cylinder plus two hemispheres, the hemisphere offsets folded in
/// with a Steiner term, rotated from the y axis onto the capsule axis.
pub fn capsule_mass(c1: Vec3, c2: Vec3, r: f32, density: f32) -> MassData {
    use crate::constants::PI;
    use crate::linalg::{TINY_SQ, quat_between_unit_vectors};
    let cylinder_height = c1.distance(c2);
    let cylinder_volume = PI * r * r * cylinder_height;
    let cylinder_mass = cylinder_volume * density;
    let sphere_volume = (4.0 / 3.0) * PI * r * r * r;
    let sphere_mass = sphere_volume * density;
    let ixx = 0.4 * sphere_mass * r * r;
    let mut inertia =
        cylinder_inertia(cylinder_mass, r, cylinder_height).add_m(Mat3::diagonal(ixx, ixx, ixx));
    let st = 0.125 * sphere_mass * (3.0 * r + 2.0 * cylinder_height) * cylinder_height;
    inertia.cx.x += st;
    inertia.cz.z += st;
    let mut rotation = Mat3::IDENTITY;
    if cylinder_height * cylinder_height > TINY_SQ {
        let direction = (c2 - c1).normalize();
        rotation = quat_between_unit_vectors(Vec3::Y, direction).to_matrix();
    }
    let mass = sphere_mass + cylinder_mass;
    let center = (c1 + c2).scale(0.5);
    MassData {
        mass,
        center,
        inertia: rotation.mul_m(inertia.mul_m(rotation.transpose())),
    }
}

/// Every index of the half-edge layout in range and every array the size the layout implies.
fn hull_topology_ok(h: &Hull) -> bool {
    let (nv, ne, nf) = (h.points.len(), h.edges.len(), h.faces.len());
    (4..=MAX_HULL_VERTICES).contains(&nv)
        && (4..=MAX_HULL_FACES).contains(&nf)
        && ne <= MAX_HULL_HALF_EDGES
        && ne % 2 == 0
        && h.vertices.len() == nv
        && h.planes.len() == nf
        && h.edge_cosines.len() == ne / 2
        && h.vertices.iter().all(|v| usize::from(v.edge) < ne)
        && h.faces.iter().all(|f| usize::from(f.edge) < ne)
        && h.edges.iter().all(|e| {
            usize::from(e.next) < ne
                && usize::from(e.twin) < ne
                && usize::from(e.origin) < nv
                && usize::from(e.face) < nf
        })
}

fn save_hull(h: &Hull, w: &mut DetWriter) {
    let Hull {
        aabb,
        inner_radius,
        center,
        vertices,
        points,
        edges,
        planes,
        faces,
        edge_cosines,
        volume,
        central_inertia,
    } = h;
    aabb.save(w);
    w.f32(*inner_radius);
    center.save(w);
    w.f32(*volume);
    central_inertia.save(w);
    w.length(points.len());
    for (p, &HullVertex { edge }) in points.iter().zip(vertices) {
        p.save(w);
        w.u8(edge);
    }
    w.length(edges.len());
    for &HullHalfEdge {
        next,
        twin,
        origin,
        face,
    } in edges
    {
        w.raw(&[next, twin, origin, face]);
    }
    for &c in edge_cosines {
        w.f32(c);
    }
    w.length(faces.len());
    for (&HullFace { edge }, &Plane { normal, offset }) in faces.iter().zip(planes) {
        w.u8(edge);
        normal.save(w);
        w.f32(offset);
    }
}

fn load_hull(r: &mut DetReader<'_>) -> Result<Hull, DetStateError> {
    let aabb = Aabb::load(r)?;
    let inner_radius = r.f32()?;
    let center = Vec3::load(r)?;
    let volume = r.f32()?;
    let central_inertia = Mat3::load(r)?;
    let nv = r.length()?;
    if nv > MAX_HULL_VERTICES {
        return Err(DetStateError::bad_value(format_args!("hull vertex count {nv}")));
    }
    let mut points = Vec::with_capacity(nv);
    let mut vertices = Vec::with_capacity(nv);
    for _ in 0..nv {
        points.push(Vec3::load(r)?);
        vertices.push(HullVertex { edge: r.u8()? });
    }
    let ne = r.length()?;
    if ne > MAX_HULL_HALF_EDGES || ne % 2 != 0 {
        return Err(DetStateError::bad_value(format_args!(
            "hull half-edge count {ne}"
        )));
    }
    let mut edges = Vec::with_capacity(ne);
    for _ in 0..ne {
        edges.push(HullHalfEdge {
            next: r.u8()?,
            twin: r.u8()?,
            origin: r.u8()?,
            face: r.u8()?,
        });
    }
    let mut edge_cosines = Vec::with_capacity(ne / 2);
    for _ in 0..ne / 2 {
        edge_cosines.push(r.f32()?);
    }
    let nf = r.length()?;
    if nf > MAX_HULL_FACES {
        return Err(DetStateError::bad_value(format_args!("hull face count {nf}")));
    }
    let mut faces = Vec::with_capacity(nf);
    let mut planes = Vec::with_capacity(nf);
    for _ in 0..nf {
        faces.push(HullFace { edge: r.u8()? });
        planes.push(Plane {
            normal: Vec3::load(r)?,
            offset: r.f32()?,
        });
    }
    let hull = Hull {
        aabb,
        inner_radius,
        center,
        vertices,
        points,
        edges,
        planes,
        faces,
        edge_cosines,
        volume,
        central_inertia,
    };
    if !hull_topology_ok(&hull) {
        return Err(DetStateError::bad_value(format_args!("hull topology")));
    }
    Ok(hull)
}

fn hash_hull(h: &Hull, mix: &mut Mix) {
    // Exhaustive so a new `Hull` field fails to compile until it is hashed.
    let Hull {
        aabb,
        inner_radius,
        center,
        vertices,
        points,
        edges,
        planes,
        faces,
        edge_cosines,
        volume,
        central_inertia,
    } = h;
    aabb.hash_into(mix);
    mix.f32(*inner_radius);
    center.hash_into(mix);
    mix.u64(vertices.len() as u64);
    for &HullVertex { edge } in vertices {
        mix.u64(u64::from(edge));
    }
    points.hash_into(mix);
    mix.u64(edges.len() as u64);
    for &HullHalfEdge {
        next,
        twin,
        origin,
        face,
    } in edges
    {
        mix.u64(u64::from(next));
        mix.u64(u64::from(twin));
        mix.u64(u64::from(origin));
        mix.u64(u64::from(face));
    }
    mix.u64(planes.len() as u64);
    for &Plane { normal, offset } in planes {
        normal.hash_into(mix);
        mix.f32(offset);
    }
    mix.u64(faces.len() as u64);
    for &HullFace { edge } in faces {
        mix.u64(u64::from(edge));
    }
    edge_cosines.hash_into(mix);
    mix.f32(*volume);
    central_inertia.hash_into(mix);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::PI;
    use crate::state::DetReadLimits;

    #[test]
    fn sphere_mass_matches_closed_form() {
        let md = sphere_mass(Vec3::ZERO, 0.5, 2.0);
        let expected = 4.0 / 3.0 * PI * 0.5 * 0.5 * 0.5 * 2.0;
        assert_eq!(md.mass, expected);
        assert_eq!(md.inertia.cx.x, 0.4 * expected * 0.25);
    }

    #[test]
    fn capsule_axis_is_the_low_inertia_axis() {
        let md = capsule_mass(Vec3::new(-1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), 0.25, 1.0);
        assert!(md.inertia.cx.x < md.inertia.cy.y);
        assert!((md.inertia.cy.y - md.inertia.cz.z).abs() <= 1e-5 * md.inertia.cy.y);
    }

    #[test]
    fn box_mass_matches_closed_form() {
        let md = Shape::cuboid(0.5, 0.25, 1.0).mass_data(1000.0);
        let mass = 1000.0 * 1.0 * 0.5 * 2.0;
        assert_eq!(md.mass, mass);
        assert_eq!(md.center, Vec3::ZERO);
        let ixx = mass * (0.5 * 0.5 + 2.0 * 2.0) / 12.0;
        assert!((md.inertia.cx.x - ixx).abs() <= 1e-5 * ixx);
        assert_eq!(md.inertia.cy.x, 0.0);
    }

    #[test]
    fn triangle_hull_mass_agrees_with_the_box_template() {
        // The same unit cube as an outward triangle hull: the tetrahedron sum must give the closed form.
        let mut points = Vec::new();
        for z in [-0.5f32, 0.5] {
            for y in [-0.5f32, 0.5] {
                for x in [-0.5f32, 0.5] {
                    points.push(Vec3::new(x, y, z));
                }
            }
        }
        let tris: [[u32; 3]; 12] = [
            [0, 2, 1],
            [1, 2, 3],
            [4, 5, 6],
            [5, 7, 6],
            [0, 1, 4],
            [1, 5, 4],
            [2, 6, 3],
            [3, 6, 7],
            [0, 4, 2],
            [2, 4, 6],
            [1, 3, 5],
            [3, 7, 5],
        ];
        let hull = Hull::from_triangles(&points, &tris).expect("a closed cube");
        let a = Shape::Hull(hull).mass_data(2.0);
        let b = Shape::cuboid(0.5, 0.5, 0.5).mass_data(2.0);
        assert!((a.mass - b.mass).abs() <= 1e-5);
        for (x, y) in [
            (a.inertia.cx, b.inertia.cx),
            (a.inertia.cy, b.inertia.cy),
            (a.inertia.cz, b.inertia.cz),
        ] {
            assert!((x - y).abs().max(Vec3::ZERO).dot(Vec3::new(1.0, 1.0, 1.0)) <= 1e-5);
        }
    }

    #[test]
    fn hull_extent_and_margin() {
        let s = Shape::cuboid(1.0, 2.0, 3.0);
        let (min, max) = s.extent(Vec3::ZERO);
        assert_eq!(min, 1.0);
        assert_eq!(max, Vec3::new(1.0, 2.0, 3.0));
        let expected = det_min(MAX_AABB_MARGIN, AABB_MARGIN_FRACTION * sqrt(14.0));
        assert_eq!(s.margin(), expected);
    }

    #[test]
    fn every_kind_round_trips_its_state() {
        let shapes = [
            Shape::sphere(Vec3::new(0.0, 1.0, 0.0), 0.5),
            Shape::capsule(Vec3::new(-1.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), 0.25),
            Shape::cuboid(0.5, 0.25, 1.0),
            Shape::half_space(Vec3::Y, 0.0),
        ];
        for s in &shapes {
            assert!(s.is_valid());
            let mut w = DetWriter::new();
            s.save(&mut w);
            let bytes = w.into_bytes().expect("small");
            let mut r = DetReader::new(&bytes, DetReadLimits::DEFAULT).expect("reader");
            let back = Shape::load(&mut r).expect("round trip");
            assert_eq!(&back, s);
            assert_eq!(back.state_hash(), s.state_hash());
        }
    }

    #[test]
    fn a_corrupt_hull_index_is_refused() {
        let mut hull = Hull::make_cube(0.5);
        hull.edges[3].next = 200;
        assert!(!Shape::Hull(hull.clone()).is_valid());
        let mut w = DetWriter::new();
        Shape::Hull(hull).save(&mut w);
        let bytes = w.into_bytes().expect("small");
        let mut r = DetReader::new(&bytes, DetReadLimits::DEFAULT).expect("reader");
        assert!(Shape::load(&mut r).is_err());
    }
}
