// SPDX-License-Identifier: ISC
// Portions ported from botanic-gen (https://github.com/Zicore/botanic-gen, commit edf3a8b90a440ac90e0e0e849b318ccdc5a0167d).
// Copyright (c) Zicore
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
// OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
//! Leaf card shapes in the local frame of one site.
//!
//! Y runs from the base (0) to the tip (1), X is the side and Z comes out of the face. A flat
//! card is half a unit wide in X (`±0.25`) so a caller that scales by the leaf size matches the
//! four-vertex quad. Fold bends the card about its length, curl rolls it into an arc and twist
//! spins it about the length. A cross plane is a second quad through the axis.

/// Which card a leaf site builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardShape {
    /// The existing four-vertex quad. [`build_card`] still returns that quad; the plant node
    /// keeps its own placement for this shape so a default graph does not change.
    Quad,
    /// A segmented card that can fold, curl and carry a cross plane.
    Bough,
    /// A ribbon that tapers toward the tip.
    Frond,
    /// A clump of narrow blades.
    Grass,
}

impl CardShape {
    /// `quad`, `bough`, `frond` or `grass`. Anything else is [`CardShape::Quad`].
    #[must_use]
    pub fn parse(name: &str) -> Self {
        match name {
            "bough" => Self::Bough,
            "frond" => Self::Frond,
            "grass" => Self::Grass,
            _ => Self::Quad,
        }
    }
}

/// The numbers that shape one card. Zero fold, curl, twist and cross plane leave a bough flat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardParams {
    /// Which shape to build.
    pub shape: CardShape,
    /// Fold about the length axis. Zero stays flat.
    pub fold: f32,
    /// Curl along the length, as an arc. Zero stays straight.
    pub curl: f32,
    /// Twist about the length axis, radians at the tip.
    pub twist: f32,
    /// Height of the cross plane relative to the card width. Zero omits the plane.
    pub cross_plane: f32,
    /// Length segments. Zero selects the shape's own default.
    pub segments: u32,
}

impl Default for CardParams {
    fn default() -> Self {
        Self {
            shape: CardShape::Quad,
            fold: 0.0,
            curl: 0.0,
            twist: 0.0,
            cross_plane: 0.0,
            segments: 0,
        }
    }
}

/// One card in local space, ready for the site frame.
#[derive(Clone, Debug, PartialEq)]
pub struct CardMesh {
    /// Local positions (X side, Y length, Z face).
    pub positions: Vec<[f32; 3]>,
    /// Unit normals in the same frame.
    pub normals: Vec<[f32; 3]>,
    /// Texture coordinates. The tip is V = 0, matching the flat quad.
    pub uvs: Vec<[f32; 2]>,
    /// Flutter weight, 0 at the base and 1 at the tip.
    pub flutter: Vec<f32>,
    /// Triangle list.
    pub indices: Vec<u32>,
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v.clamp(-4.0, 4.0) } else { 0.0 }
}

fn push_tri(idx: &mut Vec<u32>, a: u32, b: u32, c: u32) {
    idx.extend_from_slice(&[a, b, c]);
}

fn finish_normals(positions: &[[f32; 3]], indices: &[u32]) -> Vec<[f32; 3]> {
    let mut normals = vec![[0.0_f32; 3]; positions.len()];
    let mut t = 0usize;
    while t + 2 < indices.len() {
        let ia = indices[t] as usize;
        let ib = indices[t + 1] as usize;
        let ic = indices[t + 2] as usize;
        t += 3;
        if ia >= positions.len() || ib >= positions.len() || ic >= positions.len() {
            continue;
        }
        let a = positions[ia];
        let b = positions[ib];
        let c = positions[ic];
        let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = [
            e1[1] * e2[2] - e1[2] * e2[1],
            e1[2] * e2[0] - e1[0] * e2[2],
            e1[0] * e2[1] - e1[1] * e2[0],
        ];
        for i in [ia, ib, ic] {
            for k in 0..3 {
                normals[i][k] += n[k];
            }
        }
    }
    for n in &mut normals {
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if len > 1.0e-8 && len.is_finite() {
            *n = [n[0] / len, n[1] / len, n[2] / len];
        } else {
            *n = [0.0, 0.0, 1.0];
        }
    }
    normals
}

/// A segmented card. `width` is the full local width at span 1 (`0.5` puts the sides at ±0.25).
fn ribbon(ls: usize, fold: f32, curl: f32, twist: f32, taper: bool) -> CardMesh {
    let ls = ls.max(1);
    let ws = 1usize;
    let width = 0.5_f32;
    let row = ws + 1;
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    let mut flutter = Vec::new();
    for iy in 0..=ls {
        let y = iy as f32 / ls as f32;
        let span = if ls >= 2 {
            if iy == 0 {
                0.56
            } else if iy == ls {
                0.74
            } else {
                1.0
            }
        } else {
            1.0
        };
        let taper_k = if taper { 1.0 - 0.55 * y } else { 1.0 };
        for ix in 0..=ws {
            let xn = (ix as f32 / ws as f32 - 0.5) * span;
            let mut x = xn * width * taper_k;
            let mut z = xn.abs() * width * fold * 0.6 * taper_k;
            let mut yy = y;
            if curl.abs() > 1.0e-3 {
                let ang = curl * y;
                let rho = 1.0 / curl;
                yy = (rho + z) * ang.sin();
                z = -rho * (1.0 - ang.cos()) + z * ang.cos();
            }
            let (ts, tc) = (twist * y).sin_cos();
            let xr = x * tc - z * ts;
            let zr = x * ts + z * tc;
            x = xr;
            positions.push([x, yy, zr]);
            uvs.push([ix as f32 / ws as f32, 1.0 - y]);
            flutter.push(y);
        }
    }
    let mut indices = Vec::new();
    for iy in 0..ls {
        for ix in 0..ws {
            let a = (iy * row + ix) as u32;
            push_tri(&mut indices, a, a + 1, a + row as u32);
            push_tri(&mut indices, a + 1, a + row as u32 + 1, a + row as u32);
        }
    }
    let normals = finish_normals(&positions, &indices);
    CardMesh {
        positions,
        normals,
        uvs,
        flutter,
        indices,
    }
}

fn add_cross(mesh: &mut CardMesh, curl: f32, cross_plane: f32) {
    if cross_plane.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
        return;
    }
    let width = 0.5_f32;
    let h = width * cross_plane;
    let base = mesh.positions.len() as u32;
    for end in 0..2 {
        let y = end as f32;
        let (py, pz, ny, nz) = if curl.abs() > 1.0e-3 {
            let ang = curl * y;
            (ang.sin() / curl, -(1.0 - ang.cos()) / curl, ang.sin(), ang.cos())
        } else {
            (y, 0.0, 0.0, 1.0)
        };
        for side in [-1.0_f32, 1.0] {
            let off = h * (side * 0.5 + 0.18);
            mesh.positions.push([0.0, py + ny * off, pz + nz * off]);
            mesh.uvs.push([0.5 + side * 0.25, 1.0 - y]);
            mesh.flutter.push(y);
        }
    }
    push_tri(&mut mesh.indices, base, base + 1, base + 2);
    push_tri(&mut mesh.indices, base + 1, base + 3, base + 2);
    mesh.normals = finish_normals(&mesh.positions, &mesh.indices);
}

fn quad() -> CardMesh {
    CardMesh {
        positions: vec![
            [-0.25, 0.0, 0.0],
            [0.25, 0.0, 0.0],
            [0.25, 1.0, 0.0],
            [-0.25, 1.0, 0.0],
        ],
        normals: vec![[0.0, 0.0, 1.0]; 4],
        uvs: vec![[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]],
        flutter: vec![1.0; 4],
        indices: vec![0, 1, 2, 0, 2, 3],
    }
}

fn grass(segments: u32, curl: f32) -> CardMesh {
    let blades = if segments == 0 {
        4
    } else {
        (segments.clamp(1, 8) as usize).max(3)
    };
    let mut positions = Vec::new();
    let mut uvs = Vec::new();
    let mut flutter = Vec::new();
    let mut indices = Vec::new();
    for i in 0..blades {
        let yaw = std::f32::consts::TAU * i as f32 / blades as f32;
        let (ys, yc) = yaw.sin_cos();
        let base = positions.len() as u32;
        for end in 0..2 {
            let t = end as f32;
            let curve = t * t * 1.1 + curl * t;
            for (s, side) in [-1.0_f32, 1.0].into_iter().enumerate() {
                let x = side * 0.06;
                let px = x * yc - curve * 0.08 * ys;
                let pz = x * ys + curve * 0.08 * yc;
                positions.push([px, t, pz]);
                uvs.push([s as f32, 1.0 - t]);
                flutter.push(t);
            }
        }
        push_tri(&mut indices, base, base + 1, base + 3);
        push_tri(&mut indices, base, base + 3, base + 2);
    }
    let normals = finish_normals(&positions, &indices);
    CardMesh {
        positions,
        normals,
        uvs,
        flutter,
        indices,
    }
}

/// Builds one card. A bough with `segments == 0` is two length segments (6 vertices, 12 indices)
/// and is flat when fold, curl and twist are zero. A cross plane adds 4 vertices and 6 indices.
#[must_use]
pub fn build_card(params: &CardParams) -> CardMesh {
    let fold = finite(params.fold);
    let curl = finite(params.curl);
    let twist = finite(params.twist);
    let cross = finite(params.cross_plane);
    match params.shape {
        CardShape::Quad => quad(),
        CardShape::Bough => {
            let ls = if params.segments == 0 {
                2
            } else {
                params.segments.clamp(1, 8) as usize
            };
            let mut mesh = ribbon(ls, fold, curl, twist, false);
            add_cross(&mut mesh, curl, cross);
            mesh
        }
        CardShape::Frond => {
            let ls = if params.segments == 0 {
                4
            } else {
                params.segments.clamp(1, 8) as usize
            };
            let mut mesh = ribbon(ls, fold, curl, twist, true);
            add_cross(&mut mesh, curl, cross);
            mesh
        }
        CardShape::Grass => grass(params.segments, curl),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_default_bough_is_a_flat_six_vertex_card() {
        let mesh = build_card(&CardParams {
            shape: CardShape::Bough,
            ..CardParams::default()
        });
        assert_eq!(mesh.positions.len(), 6);
        assert_eq!(mesh.indices.len(), 12);
        assert!(
            mesh.positions.iter().all(|p| p[2].abs() < 1.0e-5),
            "{:?}",
            mesh.positions
        );
        let xs: Vec<f32> = mesh.positions.iter().map(|p| p[0]).collect();
        assert!(xs.iter().any(|x| *x < -0.05) && xs.iter().any(|x| *x > 0.05));
    }

    #[test]
    fn a_cross_plane_adds_four_vertices() {
        let mesh = build_card(&CardParams {
            shape: CardShape::Bough,
            cross_plane: 0.8,
            ..CardParams::default()
        });
        assert_eq!(mesh.positions.len(), 10);
        assert_eq!(mesh.indices.len(), 18);
    }

    #[test]
    fn a_frond_has_width_and_a_grass_clump_is_one_mesh() {
        let frond = build_card(&CardParams {
            shape: CardShape::Frond,
            ..CardParams::default()
        });
        let width = frond.positions.iter().map(|p| p[0]).fold(0.0_f32, f32::max)
            - frond.positions.iter().map(|p| p[0]).fold(0.0_f32, f32::min);
        assert!(width > 0.05, "frond width {width}");
        assert!(frond.indices.len().is_multiple_of(3));
        let grass = build_card(&CardParams {
            shape: CardShape::Grass,
            ..CardParams::default()
        });
        assert_eq!(grass.positions.len(), 16, "four blades, four vertices each");
        assert!(grass.indices.len().is_multiple_of(3));
        assert!(grass.flutter.contains(&0.0));
        assert!(grass.flutter.contains(&1.0));
    }
}
