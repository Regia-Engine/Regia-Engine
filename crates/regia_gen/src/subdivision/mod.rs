// SPDX-License-Identifier: MPL-2.0
//! Catmull-Clark with creases over an editable triangle mesh (ADR-15483).
//!
//! Control polygons use the existing EditMesh quad recovery. Refinement retains its own
//! polygons; it never recovers faces again. Edge and vertex sharpness decay by one per
//! step; infinity persists. Limits and tangent frames are evaluated per face corner,
//! so a hard crease can have different normals on its two sides. UV0 is face-varying.
//! No saved mesh format changes. All iteration orders and floating-point operations
//! are fixed; no native trigonometry or unordered output traversal is used.

use std::collections::{BTreeMap, BTreeSet};

use crate::edit::{EditMesh, connectivity};
use crate::{CpuMesh, GenError, MAX_VERTICES};

mod limit;
mod rules;
mod topology;

use topology::{Cage, Topology};
type Point = [f64; 3];

/// Largest supported uniform level, including the convergence reference levels.
pub const MAX_LEVEL: u8 = 6;
/// Largest finite edge or vertex sharpness; infinity is accepted separately.
pub const MAX_SHARPNESS: f32 = 64.0;

/// Interpolation of geometry boundaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BoundaryRule {
    /// Cubic boundary curve: `3/4 P + 1/8 (Pprev + Pnext)`.
    #[default]
    Edges,
    /// The cubic curve, with single-control-face corners held fixed.
    EdgesAndCorners,
}

/// Face-varying UV0 interpolation, independent of geometry creases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UvInterpolation {
    /// Bilinear face refinement; existing UV values are held fixed.
    #[default]
    Linear,
    /// Smooth chart interiors with linear chart boundaries and seams.
    SmoothBoundary,
}

/// Sharpness of an undirected control-polygon edge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdgeCrease {
    /// EditMesh vertex indices. Duplicated seam vertices name the same welded positions.
    pub vertices: [u32; 2],
    /// Nonnegative sharpness, at most `MAX_SHARPNESS`, or positive infinity.
    pub sharpness: f32,
}

/// Explicit corner sharpness of a control vertex.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VertexCrease {
    /// EditMesh vertex index; duplicated seam vertices share sharpness.
    pub vertex: u32,
    /// Nonnegative sharpness, at most `MAX_SHARPNESS`, or positive infinity.
    pub sharpness: f32,
}

/// Session options for uniform subdivision. Levels 1–4 are intended for preview.
#[derive(Clone, Debug, PartialEq)]
pub struct SubdivisionOptions {
    /// Uniform levels, `1..=MAX_LEVEL`.
    pub level: u8,
    /// Geometry boundary behavior.
    pub boundary: BoundaryRule,
    /// Face-varying UV0 behavior.
    pub uv_interpolation: UvInterpolation,
    /// Edge sharpness; repeated aliases combine by maximum sharpness.
    pub edges: Vec<EdgeCrease>,
    /// Explicit corner sharpness; repeated aliases combine by maximum sharpness.
    pub vertices: Vec<VertexCrease>,
}
impl Default for SubdivisionOptions {
    fn default() -> Self {
        Self {
            level: 1,
            boundary: BoundaryRule::Edges,
            uv_interpolation: UvInterpolation::Linear,
            edges: Vec::new(),
            vertices: Vec::new(),
        }
    }
}

/// A limit position and an oriented orthonormal frame for one face corner.
/// Tangents are unit directions along the characteristic tangent plane, not UV derivatives.
/// A geometrically collapsed sector has zero directions and normal.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LimitFrame {
    /// Object-space limit position.
    pub position: [f32; 3],
    /// Unit tangent in the direction of the outgoing polygon edge.
    pub tangent_u: [f32; 3],
    /// Unit tangent perpendicular to `tangent_u`, in this face's tangent plane.
    pub tangent_v: [f32; 3],
    /// Unit normal, following the control face's winding.
    pub normal: [f32; 3],
}

/// Refined geometry and limit samples. Vertices are split per quad corner for UV seams
/// and hard normals; identical geometry corners still have bit-identical positions.
#[derive(Clone, Debug, PartialEq)]
pub struct Subdivision {
    /// Refined control mesh triangulated with diagonal 0–2, retaining material slots and UV0.
    pub mesh: EditMesh,
    /// The retained quads, indexed into `mesh.positions`.
    pub quads: Vec<[u32; 4]>,
    /// One limit frame per `mesh.positions` entry.
    pub limit: Vec<LimitFrame>,
}
impl Subdivision {
    /// A renderable mesh projected to the limit surface, with normals and geometric tangents.
    /// Tangents describe the geometric frame, not a tangent-space normal-map UV basis.
    #[must_use]
    pub fn limit_mesh(&self) -> CpuMesh {
        let _span = tracing::trace_span!("regia_gen::subdivision::limit_mesh").entered();
        CpuMesh {
            positions: self.limit.iter().map(|s| s.position).collect(),
            normals: self.limit.iter().map(|s| s.normal).collect(),
            tangents: self
                .limit
                .iter()
                .map(|s| [s.tangent_u[0], s.tangent_u[1], s.tangent_u[2], 1.0])
                .collect(),
            uvs: self.mesh.uvs.clone(),
            indices: self.mesh.triangles.as_flattened().to_vec(),
            ..CpuMesh::default()
        }
    }
}

/// Uniformly refines a welded manifold EditMesh and evaluates its face-corner limits.
///
/// Face recovery follows `edit::connectivity`: coplanar same-material triangle pairs
/// sharing their longest edge become quads. Other triangles remain control faces.
/// Isolated vertices are ignored. Boundaries are allowed; disconnected vertex fans,
/// inconsistent winding and repeated face vertices are refused. The input is untouched.
///
/// # Errors
/// `GenError::InvalidInput` for invalid topology, sharpness, crease indices or levels;
/// `GenError::TooLarge` if any generated corner count exceeds `MAX_VERTICES`.
pub fn subdivide(mesh: &EditMesh, options: &SubdivisionOptions) -> Result<Subdivision, GenError> {
    let _span = tracing::debug_span!("regia_gen::subdivision", level = options.level).entered();
    if !(1..=MAX_LEVEL).contains(&options.level) {
        return Err(invalid("subdivision level must be 1 through 6"));
    }
    let (mut cage, mut uv) = Cage::from_edit_mesh(mesh, options)?;
    for _ in 0..options.level {
        cage = cage.refine(options.boundary, false, false)?;
        if let Some(chart) = uv.as_mut() {
            *chart = chart.refine(
                BoundaryRule::Edges,
                true,
                options.uv_interpolation == UvInterpolation::Linear,
            )?;
        }
    }
    let topo = Topology::new(&cage)?;
    let frames = limit::evaluate(&cage, &topo)?;
    let mut out = Subdivision {
        mesh: EditMesh::default(),
        quads: Vec::with_capacity(cage.faces.len()),
        limit: Vec::new(),
    };
    for (fi, face) in cage.faces.iter().enumerate() {
        let start = out.mesh.positions.len() as u32;
        let quad = [start, start + 1, start + 2, start + 3];
        for (ki, &vi) in face.iter().enumerate() {
            out.mesh.positions.push(cage.positions[vi].map(|x| x as f32));
            out.limit.push(frames[fi][ki]);
            if let Some(chart) = &uv {
                let p = chart.positions[chart.faces[fi][ki]];
                out.mesh.uvs.push([p[0] as f32, p[1] as f32]);
            }
        }
        out.quads.push(quad);
        out.mesh
            .triangles
            .extend([[quad[0], quad[1], quad[2]], [quad[0], quad[2], quad[3]]]);
        out.mesh.materials.extend([cage.materials[fi]; 2]);
    }
    out.mesh.validate()?;
    Ok(out)
}

fn invalid(message: impl Into<String>) -> GenError {
    GenError::InvalidInput(message.into())
}
fn key(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}
fn add(a: Point, b: Point) -> Point {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn sub(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
fn mul(a: Point, w: f64) -> Point {
    a.map(|x| x * w)
}
fn average(points: impl Iterator<Item = Point>, count: usize) -> Point {
    mul(points.fold([0.; 3], add), 1. / count as f64)
}
fn checked_count(count: usize) -> Result<(), GenError> {
    if count > MAX_VERTICES {
        return Err(GenError::TooLarge {
            what: "subdivision corners",
            value: count,
            limit: MAX_VERTICES,
        });
    }
    Ok(())
}
fn sharpness(s: f32) -> Result<f64, GenError> {
    if s.is_nan() || s < 0. || (s.is_finite() && s > MAX_SHARPNESS) {
        return Err(invalid(
            "sharpness must be nonnegative, at most 64, or positive infinity",
        ));
    }
    Ok(f64::from(s))
}
