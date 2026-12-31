// SPDX-License-Identifier: MPL-2.0
//! Large closed solid booleans through the validated, source-tracked `regia_mesh_bool` kernel.
//!
//! [`crate::union`], [`crate::difference`] and [`crate::intersection`] stay on the exact-predicate
//! arrangement of the `csg` module, whose bytes match on every platform. This path takes operands
//! past that module's budget and reports where each result triangle came from; its backend's
//! transcendentals do not promise equal bytes across platforms.
//!
//! Exact position welding joins attribute seams before the operation. Source-triangle
//! barycentric coordinates transfer normals and UVs onto the flat-split result.
use std::collections::HashMap;

use regia_mesh_bool::{BoolOp, BoolResult, FaceSource, Mesh};

use crate::{CpuMesh, GenError, check_vertices, weld_key};

mod rounded;

/// Maximum triangle count of either operand of [`boolean_with_provenance`], checked before topology
/// work starts. [`crate::MAX_CSG_TRIANGLES`] is the smaller budget of the exact-predicate booleans.
/// The result is also bounded by [`crate::MAX_VERTICES`].
pub const MAX_BOOLEAN_TRIANGLES: usize = 1_000_000;

/// Procedural result with original triangle provenance and intersection seams.
#[derive(Clone, Debug)]
pub struct CsgResult {
    /// Render mesh with three attribute vertices per triangle.
    pub mesh: CpuMesh,
    /// Source triangle for each result triangle; `face` equals `triangle`.
    pub sources: Vec<FaceSource>,
    /// Seam endpoint indices into `mesh.positions`, using the first corner copy.
    pub seam_edges: Vec<[u32; 2]>,
}

struct Operand {
    positions: Vec<[f64; 3]>,
    triangles: Vec<[u32; 3]>,
}

impl Operand {
    fn borrowed(&self) -> Mesh<'_> {
        Mesh {
            positions: &self.positions,
            triangles: &self.triangles,
            source_ids: None,
        }
    }
}

fn operand(mesh: &CpuMesh, input: bool) -> Result<Operand, GenError> {
    if input && mesh.indices.len() / 3 > MAX_BOOLEAN_TRIANGLES {
        return Err(GenError::TooLarge {
            what: "boolean operand triangles",
            value: mesh.indices.len() / 3,
            limit: MAX_BOOLEAN_TRIANGLES,
        });
    }
    if !mesh.indices.len().is_multiple_of(3)
        || (input && mesh.indices.is_empty())
        || mesh.indices.iter().any(|&i| i as usize >= mesh.positions.len())
        || mesh.positions.iter().flatten().any(|x| !x.is_finite())
        || mesh.normals.iter().flatten().any(|x| !x.is_finite())
        || mesh.uvs.iter().flatten().any(|x| !x.is_finite())
        || (!mesh.normals.is_empty() && mesh.normals.len() != mesh.positions.len())
        || (!mesh.uvs.is_empty() && mesh.uvs.len() != mesh.positions.len())
    {
        return Err(GenError::InvalidInput(
            "boolean mesh has invalid indices, positions or attributes, or is empty".into(),
        ));
    }
    let mut positions = Vec::new();
    let mut ids = HashMap::new();
    let mut triangles = Vec::with_capacity(mesh.indices.len() / 3);
    for triangle in mesh.indices.as_chunks::<3>().0 {
        triangles.push(triangle.map(|v| {
            let p = mesh.positions[v as usize];
            *ids.entry(weld_key(p)).or_insert_with(|| {
                let id = positions.len() as u32;
                positions.push(p.map(|x| f64::from(x + 0.0)));
                id
            })
        }));
    }
    Ok(Operand { positions, triangles })
}

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i] - b[i])
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

// Project onto the largest normal component to avoid a nearly edge-on denominator.
fn weights(p: [f64; 3], [a, b, c]: [[f64; 3]; 3]) -> [f64; 3] {
    let normal = cross(sub(b, a), sub(c, a));
    let mut axis = 0;
    for i in 1..3 {
        if normal[i].abs() > normal[axis].abs() {
            axis = i;
        }
    }
    let u = cross(sub(b, p), sub(c, p))[axis] / normal[axis];
    let v = cross(sub(c, p), sub(a, p))[axis] / normal[axis];
    [u, v, (1.0 - u) - v]
}

fn interpolate<const N: usize>(values: [[f64; N]; 3], w: [f64; 3]) -> [f64; N] {
    std::array::from_fn(|i| (values[0][i] * w[0] + values[1][i] * w[1]) + values[2][i] * w[2])
}

fn finish(result: BoolResult, inputs: [&CpuMesh; 2], op: BoolOp) -> Result<CsgResult, GenError> {
    let _span = tracing::info_span!("csg_attributes", triangles = result.triangles.len()).entered();
    check_vertices(result.triangles.len().saturating_mul(3))?;
    let result = rounded::convert(result)?;
    let mut mesh = CpuMesh::default();
    let mut first_corner = vec![u32::MAX; result.positions.len()];
    for (triangle, source) in result.triangles.iter().zip(&result.sources) {
        let input = inputs[source.operand as usize];
        let original = input.indices.as_chunks::<3>().0[source.triangle as usize];
        let p = original.map(|i| input.positions[i as usize].map(f64::from));
        let face_normal = cross(sub(p[1], p[0]), sub(p[2], p[0]));
        let normals = original.map(|i| {
            input
                .normals
                .get(i as usize)
                .map_or(face_normal, |n| n.map(f64::from))
        });
        let uvs = original.map(|i| {
            input
                .uvs
                .get(i as usize)
                .copied()
                .unwrap_or([0.; 2])
                .map(f64::from)
        });
        for &v in triangle {
            let position = result.positions[v as usize];
            let w = weights(position, p);
            let mut normal = interpolate(normals, w);
            let length = ((normal[0] * normal[0] + normal[1] * normal[1]) + normal[2] * normal[2]).sqrt();
            if length > 0. {
                let sign = if op == BoolOp::Difference && source.operand == 1 {
                    -1.
                } else {
                    1.
                };
                normal = normal.map(|x| sign * x / length);
            }
            let index = mesh.positions.len() as u32;
            if first_corner[v as usize] == u32::MAX {
                first_corner[v as usize] = index;
            }
            mesh.positions.push(position.map(|x| x as f32));
            mesh.normals.push(normal.map(|x| x as f32));
            mesh.uvs.push(interpolate(uvs, w).map(|x| x as f32));
            mesh.indices.push(index);
        }
    }
    // Rounding to f32 can collapse a narrow feature; refuse it rather than return an open solid.
    let rounded = operand(&mesh, false)?;
    regia_mesh_bool::verify_closed(&rounded.borrowed())
        .map_err(|e| GenError::InvalidInput(format!("the result is not closed after f32 conversion: {e}")))?;
    let seam_edges = result
        .seam_edges
        .into_iter()
        .map(|edge| edge.map(|v| first_corner[v as usize]))
        .collect();
    Ok(CsgResult {
        mesh,
        sources: result.sources,
        seam_edges,
    })
}

/// Compute a closed boolean and retain source triangles and seam edges.
///
/// Inputs use object-space positions in the same coordinate frame. Equal f32 positions
/// are welded in first-use order, including signed zero. Normals and UVs interpolate
/// within each original triangle; cutter normals reverse for difference. Other optional
/// attributes are dropped. Empty results are valid; empty inputs are refused.
/// Thread count does not change output bytes; cross-platform transcendentals in the
/// backend retain the limitation documented by `regia_mesh_bool::boolean`.
///
/// # Errors
/// Returns [`GenError::TooLarge`] for the operand/output limits, or
/// [`GenError::InvalidInput`] for invalid solids, kernel failures or f32 collapse.
#[tracing::instrument(skip_all, fields(?op))]
pub fn boolean_with_provenance(a: &CpuMesh, b: &CpuMesh, op: BoolOp) -> Result<CsgResult, GenError> {
    let left = operand(a, true)?;
    let right = operand(b, true)?;
    let result = regia_mesh_bool::boolean(&left.borrowed(), &right.borrowed(), op)
        .map_err(|e| GenError::InvalidInput(format!("boolean operands or result are not closed: {e}")))?;
    finish(result, [a, b], op)
}
