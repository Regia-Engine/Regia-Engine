// SPDX-License-Identifier: MPL-2.0
//! Private boolmesh boundary; no backend vector type escapes these functions.
use boolmesh::prelude::{Manifold, OpType};

use crate::{BoolError, BoolOp, BoolResult, FaceSource, Mesh, MeshLocation, validation};

fn sources(mesh: &Mesh<'_>, operand: u32) -> Vec<FaceSource> {
    (0..mesh.triangles.len())
        .map(|triangle| {
            let id = validation::face_id(mesh, triangle);
            FaceSource {
                operand,
                face: id.face,
                triangle: id.triangle,
            }
        })
        .collect()
}

#[tracing::instrument(skip_all, fields(operand = operand, triangles = mesh.triangles.len()))]
fn construct(mesh: &Mesh<'_>, operand: u32) -> Result<Manifold, BoolError> {
    let positions: Vec<f64> = mesh.positions.iter().flatten().copied().collect();
    let indices: Vec<usize> = mesh.triangles.iter().flatten().map(|&v| v as usize).collect();
    let construction_error = |message| BoolError::Construction {
        operand,
        message,
        faces: (0..mesh.triangles.len())
            .map(|f| validation::face_id(mesh, f))
            .collect(),
    };
    let mut manifold = Manifold::new(&positions, &indices).map_err(construction_error)?;
    if manifold.nf != mesh.triangles.len() || manifold.coplanar.len() != manifold.nf {
        return Err(construction_error(
            "constructor changed the validated triangle count".into(),
        ));
    }
    // Distinct groups prevent coplanar cleanup from crossing original triangle regions.
    // Groups refer to constructor-sorted faces; native sources retain the original indices.
    for (i, group) in manifold.coplanar.iter_mut().enumerate() {
        *group = i as i32;
    }
    Ok(manifold)
}

fn construct_pair(a: &Mesh<'_>, b: &Mesh<'_>, b_operand: u32) -> Result<(Manifold, Manifold), BoolError> {
    #[cfg(feature = "rayon")]
    if a.triangles.len() >= 50_000 && b.triangles.len() >= 50_000 {
        let parent = tracing::Span::current();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let (left, right) = rayon::join(
            || tracing::dispatcher::with_default(&dispatch, || parent.in_scope(|| construct(a, 0))),
            || tracing::dispatcher::with_default(&dispatch, || parent.in_scope(|| construct(b, b_operand))),
        );
        // Preserve operand order and left-error priority regardless of worker completion order.
        return Ok((left?, right?));
    }
    Ok((construct(a, 0)?, construct(b, b_operand)?))
}

fn identity(mesh: &Mesh<'_>, sources: &[FaceSource]) -> BoolResult {
    BoolResult {
        positions: mesh.positions.to_vec(),
        triangles: mesh.triangles.to_vec(),
        sources: sources.to_vec(),
        seam_edges: Vec::new(),
    }
}

#[tracing::instrument(skip_all, fields(?op))]
fn combine(
    a: &Mesh<'_>,
    b: &Mesh<'_>,
    a_sources: &[FaceSource],
    b_sources: &[FaceSource],
    b_operand: u32,
    op: BoolOp,
) -> Result<BoolResult, BoolError> {
    let mut output = if a.triangles.is_empty() || b.triangles.is_empty() {
        match op {
            BoolOp::Union if a.triangles.is_empty() => identity(b, b_sources),
            BoolOp::Union | BoolOp::Difference if b.triangles.is_empty() => identity(a, a_sources),
            _ => BoolResult::default(),
        }
    } else {
        let (ma, mb) = construct_pair(a, b, b_operand)?;
        let operation = match op {
            BoolOp::Union => OpType::Add,
            BoolOp::Difference => OpType::Subtract,
            BoolOp::Intersection => OpType::Intersect,
        };
        let result = {
            let _span = tracing::info_span!("mesh_bool_kernel").entered();
            boolmesh::compute_boolean_with_sources(&ma, &mb, operation)
        };
        match result {
            Err(boolmesh::BooleanError::Empty) => BoolResult::default(),
            Err(boolmesh::BooleanError::Failed(message)) => {
                return Err(BoolError::Kernel {
                    message,
                    sources: a_sources.iter().chain(b_sources).copied().collect(),
                });
            }
            Ok((manifold, native)) => {
                let _span = tracing::info_span!("mesh_bool_map_result").entered();
                if !manifold.hs.len().is_multiple_of(3)
                    || manifold.hs.len() / 3 != native.len()
                    || manifold.ps.len() > u32::MAX as usize
                {
                    return Err(BoolError::InvalidResult {
                        message: "halfedge, vertex, or source count is invalid".into(),
                    });
                }
                let mut triangles = Vec::with_capacity(native.len());
                for face in manifold.hs.as_chunks::<3>().0 {
                    let mut triangle = [0; 3];
                    for (i, half) in face.iter().enumerate() {
                        triangle[i] = u32::try_from(half.tail).map_err(|_| BoolError::InvalidResult {
                            message: "vertex index exceeds u32".into(),
                        })?;
                    }
                    triangles.push(triangle);
                }
                let maps = [a_sources, b_sources];
                let mut sources = Vec::with_capacity(native.len());
                let mut invalid = Vec::new();
                for (f, source) in native.into_iter().enumerate() {
                    let mapped = source
                        .and_then(|s| maps.get(s.operand).and_then(|map| map.get(s.triangle)))
                        .copied();
                    if let Some(source) = mapped {
                        sources.push(source);
                    } else {
                        invalid.push(f as u32);
                    }
                }
                if !invalid.is_empty() {
                    return Err(BoolError::InvalidProvenance { triangles: invalid });
                }
                BoolResult {
                    positions: manifold.ps.iter().map(|p| p.to_array()).collect(),
                    triangles,
                    sources,
                    seam_edges: Vec::new(),
                }
            }
        }
    };
    let ids: Vec<_> = output.sources.iter().map(|source| source.face).collect();
    let result_mesh = Mesh {
        source_ids: Some(&ids),
        ..output.as_mesh()
    };
    let edges = validation::validate(&result_mesh, MeshLocation::Output)?;
    output.seam_edges = edges
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|pair| {
            (output.sources[pair[0].triangle as usize].operand
                != output.sources[pair[1].triangle as usize].operand)
                .then_some(pair[0].vertices)
        })
        .collect();
    Ok(output)
}

fn check_sources(result: &BoolResult, inputs: &[Mesh<'_>]) -> Result<(), BoolError> {
    let invalid = result
        .sources
        .iter()
        .enumerate()
        .filter_map(|(f, source)| {
            let valid = inputs.get(source.operand as usize).is_some_and(|input| {
                (source.triangle as usize) < input.triangles.len()
                    && validation::face_id(input, source.triangle as usize).face == source.face
            });
            (!valid).then_some(f as u32)
        })
        .collect::<Vec<_>>();
    if invalid.is_empty() && result.sources.len() == result.triangles.len() {
        Ok(())
    } else {
        Err(BoolError::InvalidProvenance { triangles: invalid })
    }
}

/// Compute union, difference or intersection, preserving original source triangles.
///
/// Inputs must be closed oriented solids without self-intersections. Every input
/// passes `verify_closed` checks before construction, and every result is checked
/// before it is returned. A legitimate empty result has empty arrays. Caller
/// arrays are never mutated; no `glam` or backend types appear in the API.
///
/// Source regions are retained with distinct per-triangle simplification groups.
/// This can retain more triangles than a source-oblivious boolean. The optional
/// `rayon` feature must produce the same bytes as the default serial path.
/// Cross-platform digest tests cover fixtures, but platform transcendentals in
/// the backend remain a determinism limitation (ADR-15402).
#[tracing::instrument(skip_all, fields(?op, a_triangles = a.triangles.len(), b_triangles = b.triangles.len()))]
pub fn boolean(a: &Mesh<'_>, b: &Mesh<'_>, op: BoolOp) -> Result<BoolResult, BoolError> {
    validation::validate(a, MeshLocation::Input(0))?;
    validation::validate(b, MeshLocation::Input(1))?;
    let output = combine(a, b, &sources(a, 0), &sources(b, 1), 1, op)?;
    check_sources(&output, &[*a, *b])?;
    Ok(output)
}

/// Apply `op` from left to right, preserving each original batch operand index.
///
/// Difference means `((inputs[0] - inputs[1]) - inputs[2]) ...`; intersection
/// and union use the same fixed order. Zero inputs return the empty solid. One
/// input returns its validated geometry with operand-zero provenance. All inputs
/// are validated even if an earlier intersection or difference becomes empty.
/// Intermediate source maps are composed rather than relabeled as operand zero.
#[tracing::instrument(skip_all, fields(?op, operands = inputs.len()))]
pub fn boolean_many(inputs: &[Mesh<'_>], op: BoolOp) -> Result<BoolResult, BoolError> {
    if inputs.len() > u32::MAX as usize {
        return Err(BoolError::TooManyOperands);
    }
    for (i, input) in inputs.iter().enumerate() {
        validation::validate(input, MeshLocation::Input(i as u32))?;
    }
    let Some(first) = inputs.first() else {
        return Ok(BoolResult::default());
    };
    let mut result = identity(first, &sources(first, 0));
    for (i, input) in inputs.iter().enumerate().skip(1) {
        result = combine(
            &result.as_mesh(),
            input,
            &result.sources,
            &sources(input, i as u32),
            i as u32,
            op,
        )?;
    }
    check_sources(&result, inputs)?;
    Ok(result)
}
