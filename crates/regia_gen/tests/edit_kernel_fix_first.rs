// SPDX-License-Identifier: MPL-2.0
//! Additional review-z coverage: bevel quality off the axes and position-welded topology.

use regia_gen::edit::{EditMesh, bevel_edges, connectivity};
use regia_gen::mesh_stats;

fn pyramid() -> EditMesh {
    EditMesh {
        positions: vec![
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 2.0, 0.0],
            [0.0, 2.0, 0.0],
            [1.0, 1.0, 1.5],
        ],
        uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0], [0.5, 0.5]],
        triangles: vec![[0, 3, 2], [0, 2, 1], [0, 1, 4], [1, 2, 4], [2, 3, 4], [3, 0, 4]],
        materials: vec![0; 6],
    }
}

#[test]
fn bevel_fan_slide_points_do_not_strand_slivers_after_rotation_or_scaling() {
    for scale in [0.1, 1.0, 10.0] {
        for rotated in [false, true] {
            let mut m = pyramid();
            for p in &mut m.positions {
                let [x, y, z] = *p;
                *p = if rotated {
                    [0.8 * x - 0.6 * z, y, 0.6 * x + 0.8 * z]
                } else {
                    [x, y, z]
                }
                .map(|v| v * scale);
            }
            for edge in 0..4 {
                for width in [0.1, 0.24, 0.3, 0.5] {
                    for segments in [1, 2, 4, 16] {
                        let out = bevel_edges(&m, &[(4, edge)], width * scale, segments, None)
                            .expect("a narrow lateral-edge bevel");
                        assert!(mesh_stats(&out.to_cpu_mesh()).watertight);
                        for tri in &out.triangles {
                            let [a, b, c] = tri.map(|i| out.positions[i as usize].map(f64::from));
                            let u: [f64; 3] = std::array::from_fn(|k| b[k] - a[k]);
                            let v: [f64; 3] = std::array::from_fn(|k| c[k] - a[k]);
                            let n = [
                                u[1] * v[2] - u[2] * v[1],
                                u[2] * v[0] - u[0] * v[2],
                                u[0] * v[1] - u[1] * v[0],
                            ];
                            let area2 = n.iter().map(|x| x * x).sum::<f64>();
                            assert!(
                                area2 > 1e-12 * f64::from(scale).powi(4),
                                "scale {scale}, rotated {rotated}, edge {edge}, width {width}, \
                                 segments {segments}, triangle {tri:?}: {area2}"
                            );
                        }
                        assert_eq!(
                            out,
                            bevel_edges(&m, &[(4, edge)], width * scale, segments, None).expect("same bevel")
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn separate_indices_at_the_same_positions_cannot_separate_coincident_sheet_edges() {
    // Four side-wall triangles incident to one segment, as at an extruded pinch vertex.
    // Splitting every corner is the strongest index separation without moving geometry.
    let out = EditMesh {
        positions: vec![
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [-1.0, 0.0, 0.0],
        ],
        uvs: vec![[0.0; 2]; 6],
        triangles: vec![[0, 1, 2], [1, 0, 3], [0, 1, 4], [1, 0, 5]],
        materials: vec![0; 4],
    };
    let before = mesh_stats(&out.to_cpu_mesh());
    assert!(before.non_manifold_edges > 0);
    let mut split = EditMesh::default();
    for (tri, &slot) in out.triangles.iter().zip(&out.materials) {
        let base = split.positions.len() as u32;
        split.positions.extend(tri.map(|i| out.positions[i as usize]));
        split.uvs.extend(tri.map(|i| out.uvs[i as usize]));
        split.triangles.push([base, base + 1, base + 2]);
        split.materials.push(slot);
    }
    let after = mesh_stats(&split.to_cpu_mesh());
    assert_eq!(before.non_manifold_edges, after.non_manifold_edges);
    assert_eq!(before.boundary_edges, after.boundary_edges);
    assert_eq!(before.welded_positions, after.welded_positions);
    let original_conn = connectivity(&out).expect("original connectivity");
    let split_conn = connectivity(&split).expect("split connectivity");
    assert_eq!(original_conn.non_manifold_edges, split_conn.non_manifold_edges);
    assert_eq!(original_conn.opposite, split_conn.opposite);
}
