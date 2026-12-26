// SPDX-License-Identifier: MPL-2.0
//! Preserve closed topology when f64 intersection points round to f32.
use std::collections::HashMap;

use regia_mesh_bool::BoolResult;

use super::{cross, sub};
use crate::{GenError, weld_key};

fn failure() -> GenError {
    GenError::InvalidInput("boolean topology cannot be represented as a closed f32 mesh".into())
}

fn edges([a, b, c]: [u32; 3]) -> [[u32; 2]; 3] {
    [[a, b], [b, c], [c, a]]
}

fn degenerate(positions: &[[f64; 3]], triangle: [u32; 3]) -> bool {
    let [a, b, c] = triangle.map(|v| positions[v as usize]);
    cross(sub(b, a), sub(c, a)) == [0.; 3]
}

#[tracing::instrument(skip_all, fields(triangles = result.triangles.len()))]
pub(super) fn convert(result: BoolResult) -> Result<BoolResult, GenError> {
    if result.triangles.is_empty() {
        return Ok(BoolResult::default());
    }
    let mut rounded = BoolResult::default();
    let mut vertices = HashMap::new();
    let mapping: Vec<u32> = result
        .positions
        .iter()
        .map(|p| {
            let p = p.map(|x| x as f32);
            *vertices.entry(weld_key(p)).or_insert_with(|| {
                let id = rounded.positions.len() as u32;
                rounded.positions.push(p.map(|x| f64::from(x + 0.0)));
                id
            })
        })
        .collect();
    for (triangle, source) in result.triangles.into_iter().zip(result.sources) {
        let t = triangle.map(|v| mapping[v as usize]);
        if t[0] != t[1] && t[1] != t[2] && t[2] != t[0] {
            rounded.triangles.push(t);
            rounded.sources.push(source);
        }
    }
    if rounded.triangles.is_empty() {
        return Err(failure());
    }
    let mut directed = HashMap::with_capacity(rounded.triangles.len() * 3);
    for (face, &triangle) in rounded.triangles.iter().enumerate() {
        for edge in edges(triangle) {
            if directed.insert(edge, face).is_some() {
                return Err(failure());
            }
        }
    }
    for face in 0..rounded.triangles.len() {
        let t = rounded.triangles[face];
        if !degenerate(&rounded.positions, t) {
            continue;
        }
        let mut longest = 0;
        let mut longest_squared = 0.;
        for (i, [u, v]) in edges(t).into_iter().enumerate() {
            let d = sub(rounded.positions[v as usize], rounded.positions[u as usize]);
            let squared = (d[0] * d[0] + d[1] * d[1]) + d[2] * d[2];
            if squared > longest_squared {
                longest = i;
                longest_squared = squared;
            }
        }
        let [u, v, w] = [t[longest], t[(longest + 1) % 3], t[(longest + 2) % 3]];
        let neighbor = *directed.get(&[v, u]).ok_or_else(failure)?;
        let old = rounded.triangles[neighbor];
        let d = *old.iter().find(|&&x| x != u && x != v).ok_or_else(failure)?;
        let replacements = [[v, w, d], [w, u, d]];
        if replacements.iter().any(|&t| degenerate(&rounded.positions, t)) {
            return Err(failure());
        }
        for edge in edges(t).into_iter().chain(edges(old)) {
            directed.remove(&edge);
        }
        for (index, triangle) in [face, neighbor].into_iter().zip(replacements) {
            rounded.triangles[index] = triangle;
            for edge in edges(triangle) {
                if directed.insert(edge, index).is_some() {
                    return Err(failure());
                }
            }
        }
        // The removed face has zero area; both new faces cover the neighbor's source region.
        rounded.sources[face] = rounded.sources[neighbor];
    }
    regia_mesh_bool::verify_closed(&rounded.as_mesh())
        .map_err(|e| GenError::InvalidInput(format!("the rounded boolean is not closed: {e}")))?;
    for (face, &triangle) in rounded.triangles.iter().enumerate() {
        for [u, v] in edges(triangle) {
            if u < v {
                let neighbor = *directed.get(&[v, u]).ok_or_else(failure)?;
                if rounded.sources[face].operand != rounded.sources[neighbor].operand {
                    rounded.seam_edges.push([u, v]);
                }
            }
        }
    }
    rounded.seam_edges.sort_unstable();
    Ok(rounded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_mesh_bool::FaceSource;

    #[test]
    fn collinear_rounding_splits_neighbor_and_retains_its_source() {
        let positions = vec![
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [0.5, -1e-50, 0.],
        ];
        let triangles = vec![[0, 2, 4], [4, 2, 1], [0, 4, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
        let sources = (0..triangles.len())
            .map(|i| FaceSource {
                operand: u32::from(i == 3),
                face: i as u32,
                triangle: i as u32,
            })
            .collect();
        let input = BoolResult {
            positions,
            triangles,
            sources,
            seam_edges: vec![],
        };
        regia_mesh_bool::verify_closed(&input.as_mesh()).expect("f64 input closed");
        let result = convert(input).expect("rounded mesh repaired");
        regia_mesh_bool::verify_closed(&result.as_mesh()).expect("f32 result closed");
        assert_eq!(result.sources[2], result.sources[3]);
        assert_eq!(result.sources[2].triangle, 3);
        assert_eq!(result.seam_edges.len(), 4);
        assert_eq!(result.triangles.len(), 6);
    }

    #[test]
    fn rounded_zero_length_edge_removes_only_collapsed_faces() {
        let positions = vec![
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 1., 0.],
            [0., 0., 1.],
            [1e-50, 0., 0.],
        ];
        let triangles = vec![[0, 2, 4], [4, 2, 1], [0, 4, 3], [4, 1, 3], [0, 3, 2], [1, 2, 3]];
        let sources = (0..triangles.len())
            .map(|i| FaceSource {
                operand: 0,
                face: i as u32,
                triangle: i as u32,
            })
            .collect();
        let input = BoolResult {
            positions,
            triangles,
            sources,
            seam_edges: vec![],
        };
        regia_mesh_bool::verify_closed(&input.as_mesh()).expect("f64 input closed");
        let result = convert(input).expect("rounded edge collapsed");
        regia_mesh_bool::verify_closed(&result.as_mesh()).expect("f32 result closed");
        assert_eq!(result.triangles.len(), 4);
        assert_eq!(
            result.sources.iter().map(|s| s.triangle).collect::<Vec<_>>(),
            [1, 3, 4, 5]
        );
    }

    #[test]
    fn a_solid_smaller_than_f32_resolution_is_refused() {
        let positions = vec![
            [1., 1., 1.],
            [1. + 1e-8, 1., 1.],
            [1., 1. + 1e-8, 1.],
            [1., 1., 1. + 1e-8],
        ];
        let triangles = vec![[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
        let sources = (0..4)
            .map(|i| FaceSource {
                operand: 0,
                face: i,
                triangle: i,
            })
            .collect();
        let input = BoolResult {
            positions,
            triangles,
            sources,
            seam_edges: vec![],
        };
        regia_mesh_bool::verify_closed(&input.as_mesh()).expect("nonzero f64 solid");
        assert!(convert(input).is_err());
    }
}
