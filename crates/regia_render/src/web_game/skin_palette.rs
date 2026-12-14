// SPDX-License-Identifier: MPL-2.0
//! Skin palette splitting and CPU skinning for the browser Low tier (spec 141 § 3, ADR-11410).
//!
//! WebGL2 has no storage buffers, so a Low-tier skinned draw reads its joints from a uniform
//! palette of at most [`super::MAX_LOW_JOINTS`] matrices. A skin with more joints is split at cook
//! time into submeshes whose triangles together reference at most that many joints; each
//! submesh carries its palette (the global joint index of each local slot) and vertices whose
//! joint indices are rewritten to local slots. Vertices shared by two submeshes are duplicated.
//! The split is exact: every vertex keeps its influences and weights, so skinning a submesh
//! vertex with its palette gives the same position as skinning the original vertex with the full
//! joint array ([`cpu_skin_positions`] is that reference and also the CPU skinning fallback).
//!
//! Packing is greedy in index order (a triangle joins the current submesh when the union of
//! palettes still fits, else it starts the next one), which is deterministic and keeps the
//! source's draw order inside each submesh.

use std::collections::HashMap;

/// One submesh of a split skin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteSubmesh {
    /// Global joint index of each local palette slot (at most the split's `max_joints`).
    pub palette: Vec<u16>,
    /// Triangle indices into this submesh's vertices.
    pub indices: Vec<u32>,
    /// The source vertex of each submesh vertex (for copying positions, normals, UVs, …).
    pub source_vertices: Vec<u32>,
    /// Local joint slots of each submesh vertex (zero-weight influences point at slot 0).
    pub joints: Vec<[u16; 4]>,
    /// Weights of each submesh vertex, unchanged from the source.
    pub weights: Vec<[u16; 4]>,
}

/// The skin cannot be split. `code` is part of the agent protocol.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PaletteSplitError {
    /// `skin_palette_bad_mesh` (index count, vertex or joint arrays inconsistent) or
    /// `skin_palette_triangle_too_wide` (one triangle alone needs more joints than a palette).
    pub code: &'static str,
    /// Detail.
    pub message: String,
}

/// The submesh being filled, with its global-joint -> local-slot and source-vertex -> local-vertex maps.
struct OpenSubmesh {
    sub: PaletteSubmesh,
    slots: HashMap<u16, u16>,
    remap: HashMap<u32, u32>,
}

fn bad(message: String) -> PaletteSplitError {
    PaletteSplitError {
        code: "skin_palette_bad_mesh",
        message,
    }
}

/// Split a skinned triangle list into submeshes of at most `max_joints` joints each. A skin that
/// already fits returns one submesh whose palette is the joints it uses, in first-use order.
///
/// # Errors
///
/// [`PaletteSplitError`] for an index count that is not a multiple of three, an index past the
/// vertex arrays, mismatched joint/weight arrays, or a triangle wider than `max_joints`.
pub fn split_skin_palettes(
    indices: &[u32],
    joints: &[[u16; 4]],
    weights: &[[u16; 4]],
    max_joints: usize,
) -> Result<Vec<PaletteSubmesh>, PaletteSplitError> {
    let _span = tracing::trace_span!("web_low_split_skin_palettes", triangles = indices.len() / 3).entered();
    if !indices.len().is_multiple_of(3) {
        return Err(bad(format!("{} indices is not a triangle list", indices.len())));
    }
    if joints.len() != weights.len() {
        return Err(bad(format!(
            "{} joint sets but {} weight sets",
            joints.len(),
            weights.len()
        )));
    }
    let influences = |v: u32| -> Result<Vec<u16>, PaletteSplitError> {
        let i = v as usize;
        let (Some(j), Some(w)) = (joints.get(i), weights.get(i)) else {
            return Err(bad(format!("index {v} is past {} vertices", joints.len())));
        };
        Ok((0..4).filter(|k| w[*k] > 0).map(|k| j[k]).collect())
    };
    let mut out: Vec<PaletteSubmesh> = Vec::new();
    let mut current: Option<OpenSubmesh> = None;
    let (triangles, _) = indices.as_chunks::<3>();
    for tri in triangles {
        let mut needed: Vec<u16> = Vec::with_capacity(12);
        for &v in tri {
            for j in influences(v)? {
                if !needed.contains(&j) {
                    needed.push(j);
                }
            }
        }
        if needed.len() > max_joints {
            return Err(PaletteSplitError {
                code: "skin_palette_triangle_too_wide",
                message: format!(
                    "a triangle uses {} joints; a palette holds {max_joints}",
                    needed.len()
                ),
            });
        }
        let fits = current.as_ref().is_some_and(|OpenSubmesh { slots, .. }| {
            slots.len() + needed.iter().filter(|j| !slots.contains_key(j)).count() <= max_joints
        });
        if !fits {
            if let Some(done) = current.take() {
                out.push(done.sub);
            }
            current = Some(OpenSubmesh {
                sub: PaletteSubmesh {
                    palette: Vec::new(),
                    indices: Vec::new(),
                    source_vertices: Vec::new(),
                    joints: Vec::new(),
                    weights: Vec::new(),
                },
                slots: HashMap::new(),
                remap: HashMap::new(),
            });
        }
        let Some(OpenSubmesh { sub, slots, remap }) = current.as_mut() else {
            continue;
        };
        for j in &needed {
            if !slots.contains_key(j) {
                let slot = u16::try_from(sub.palette.len()).map_err(|_| bad("palette over u16".into()))?;
                slots.insert(*j, slot);
                sub.palette.push(*j);
            }
        }
        for &v in tri {
            let local = match remap.get(&v) {
                Some(local) => *local,
                None => {
                    let local = u32::try_from(sub.source_vertices.len())
                        .map_err(|_| bad("submesh vertex count over u32".into()))?;
                    let (j, w) = (joints[v as usize], weights[v as usize]);
                    let mut lj = [0u16; 4];
                    for ((dst, joint), weight) in lj.iter_mut().zip(j).zip(w) {
                        if weight > 0 {
                            *dst = slots.get(&joint).copied().unwrap_or(0);
                        }
                    }
                    sub.source_vertices.push(v);
                    sub.joints.push(lj);
                    sub.weights.push(w);
                    remap.insert(v, local);
                    local
                }
            };
            sub.indices.push(local);
        }
    }
    if let Some(done) = current {
        out.push(done.sub);
    }
    Ok(out)
}

/// Linear blend skinning on the CPU: each position is transformed by the weighted sum of its
/// joints' 3×4 affine matrices (rows). Weights are `unorm16` and are normalized by their sum.
/// The Low tier's CPU skinning fallback and the reference the palette split is checked against.
///
/// Positions whose joints index past `matrices` keep their bind-pose position.
#[must_use]
pub fn cpu_skin_positions(
    positions: &[[f32; 3]],
    joints: &[[u16; 4]],
    weights: &[[u16; 4]],
    matrices: &[[[f32; 4]; 3]],
) -> Vec<[f32; 3]> {
    let _span = tracing::trace_span!("web_low_cpu_skin", vertices = positions.len()).entered();
    positions
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let (Some(j), Some(w)) = (joints.get(i), weights.get(i)) else {
                return *p;
            };
            let total: f32 = w.iter().map(|x| f32::from(*x)).sum();
            if total <= 0.0 {
                return *p;
            }
            let mut rows = [[0.0f32; 4]; 3];
            for (joint, weight) in j.iter().zip(w) {
                if *weight == 0 {
                    continue;
                }
                let Some(m) = matrices.get(usize::from(*joint)) else {
                    return *p;
                };
                let s = f32::from(*weight) / total;
                for (row, src) in rows.iter_mut().zip(m) {
                    for (dst, value) in row.iter_mut().zip(src) {
                        *dst += value * s;
                    }
                }
            }
            let h = [p[0], p[1], p[2], 1.0];
            let dot = |r: &[f32; 4]| r[0] * h[0] + r[1] * h[1] + r[2] * h[2] + r[3] * h[3];
            [dot(&rows[0]), dot(&rows[1]), dot(&rows[2])]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_game::MAX_LOW_JOINTS;

    /// Deterministic LCG for the synthetic skin.
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as u32
        }
    }

    /// A strip of quads along a 120-joint chain: vertex i is weighted to joints near i/4, so the
    /// skin needs more than one 64-joint palette, with neighbors shared across the cut.
    /// Positions, joints, weights and triangle indices of a synthetic skin.
    type Skin = (Vec<[f32; 3]>, Vec<[u16; 4]>, Vec<[u16; 4]>, Vec<u32>);

    fn chain(joint_count: u16) -> Skin {
        let mut rng = Lcg(7);
        let rows = 2 * u32::from(joint_count);
        let mut positions = Vec::new();
        let mut joints = Vec::new();
        let mut weights = Vec::new();
        for r in 0..rows {
            for side in 0..2u32 {
                positions.push([side as f32, r as f32 * 0.25, 0.0]);
                let base = u16::try_from(r / 2).unwrap_or(0).min(joint_count - 1);
                let next = (base + 1).min(joint_count - 1);
                let a = 30_000 + (rng.next() % 20_000) as u16;
                let b = 65_535 - a;
                joints.push([base, next, 0, 0]);
                weights.push([a, b, 0, 0]);
            }
        }
        let mut indices = Vec::new();
        for r in 0..rows - 1 {
            let v = r * 2;
            indices.extend_from_slice(&[v, v + 1, v + 2, v + 1, v + 3, v + 2]);
        }
        (positions, joints, weights, indices)
    }

    fn matrices(n: usize) -> Vec<[[f32; 4]; 3]> {
        let mut rng = Lcg(99);
        (0..n)
            .map(|_| {
                let t = |rng: &mut Lcg| (rng.next() % 1000) as f32 / 500.0 - 1.0;
                let (a, b, c) = (t(&mut rng), t(&mut rng), t(&mut rng));
                // A rotation about z by a small angle plus a translation.
                let (s, co) = (a * 0.3).sin_cos();
                [[co, -s, 0.0, a], [s, co, 0.0, b], [0.0, 0.0, 1.0, c]]
            })
            .collect()
    }

    #[test]
    fn a_120_joint_skin_splits_into_palettes_that_skin_identically() {
        let (positions, joints, weights, indices) = chain(120);
        let subs = split_skin_palettes(&indices, &joints, &weights, MAX_LOW_JOINTS as usize).expect("split");
        assert_eq!(
            subs.len(),
            2,
            "120 joints in chain order need two 64-joint palettes"
        );
        let mats = matrices(120);
        let reference = cpu_skin_positions(&positions, &joints, &weights, &mats);
        let mut triangles = 0usize;
        for sub in &subs {
            assert!(sub.palette.len() <= MAX_LOW_JOINTS as usize);
            assert!(sub.indices.len().is_multiple_of(3));
            triangles += sub.indices.len() / 3;
            // Skin the submesh with its own palette only.
            let local_mats: Vec<[[f32; 4]; 3]> = sub.palette.iter().map(|g| mats[usize::from(*g)]).collect();
            let local_pos: Vec<[f32; 3]> = sub
                .source_vertices
                .iter()
                .map(|v| positions[*v as usize])
                .collect();
            let skinned = cpu_skin_positions(&local_pos, &sub.joints, &sub.weights, &local_mats);
            for (local, src) in sub.source_vertices.iter().enumerate() {
                let want = reference[*src as usize];
                let got = skinned[local];
                for (a, b) in want.iter().zip(got) {
                    assert!((a - b).abs() < 1e-5, "vertex {src}: {want:?} vs {got:?}");
                }
            }
            for &i in &sub.indices {
                assert!((i as usize) < sub.source_vertices.len());
            }
        }
        assert_eq!(
            triangles,
            indices.len() / 3,
            "every triangle lands in exactly one submesh"
        );
        // Order is preserved: concatenating submesh triangles, mapped back, gives the source list.
        let rebuilt: Vec<u32> = subs
            .iter()
            .flat_map(|s| s.indices.iter().map(move |i| s.source_vertices[*i as usize]))
            .collect();
        assert_eq!(rebuilt, indices);
    }

    #[test]
    fn a_skin_that_fits_stays_whole_and_bad_meshes_are_refused() {
        let (_, joints, weights, indices) = chain(40);
        let subs = split_skin_palettes(&indices, &joints, &weights, 64).expect("fits");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].palette.len(), 40);
        let err = split_skin_palettes(&indices[..4], &joints, &weights, 64).expect_err("not triangles");
        assert_eq!(err.code, "skin_palette_bad_mesh");
        let err = split_skin_palettes(&[0, 1, 9999], &joints, &weights, 64).expect_err("index");
        assert_eq!(err.code, "skin_palette_bad_mesh");
        let wide_j = [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]];
        let wide_w = [[1, 1, 1, 1]; 3];
        let err = split_skin_palettes(&[0, 1, 2], &wide_j, &wide_w, 8).expect_err("wide");
        assert_eq!(err.code, "skin_palette_triangle_too_wide");
    }

    #[test]
    fn cpu_skinning_normalizes_weights_and_keeps_unskinnable_vertices() {
        let mats = [
            [[1.0, 0.0, 0.0, 2.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0]],
            [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 4.0], [0.0, 0.0, 1.0, 0.0]],
        ];
        let out = cpu_skin_positions(
            &[[0.0; 3], [1.0, 1.0, 1.0], [5.0, 5.0, 5.0]],
            &[[0, 1, 0, 0], [0, 0, 0, 0], [7, 0, 0, 0]],
            &[[100, 100, 0, 0], [0, 0, 0, 0], [65_535, 0, 0, 0]],
            &mats,
        );
        assert_eq!(out[0], [1.0, 2.0, 0.0]);
        assert_eq!(out[1], [1.0, 1.0, 1.0], "zero weights keep the bind pose");
        assert_eq!(
            out[2],
            [5.0, 5.0, 5.0],
            "a joint past the palette keeps the bind pose"
        );
    }
}
