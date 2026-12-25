// SPDX-License-Identifier: MPL-2.0
//! Boulders for the stills: a subdivided icosahedron cut by random planes, roughened by 3D noise and
//! textured by box projection, so a close rock has silhouette, facets and grain.

use std::collections::HashMap;

use regia_core::glam::{Mat3, Quat, Vec3};
use regia_render::LabVertex;
use regia_terrain::noise::{hash2, value_noise3};

/// A triangle mesh in the renderer's vertex format.
#[derive(Clone, Default)]
pub struct Mesh {
    /// Vertices.
    pub vertices: Vec<LabVertex>,
    /// Triangle indices.
    pub indices: Vec<u32>,
}

impl Mesh {
    /// Appends `other` turned by `rotation`, scaled and moved, its vertex colors times `tint`.
    /// The texture keeps its size in metres whatever the scale.
    pub fn append(&mut self, other: &Self, rotation: Quat, scale: Vec3, at: Vec3, tint: [f32; 3]) {
        let base = self.vertices.len() as u32;
        let basis = Mat3::from_quat(rotation);
        for v in &other.vertices {
            let mut out = *v;
            out.position = (basis * (Vec3::from_array(v.position) * scale) + at).to_array();
            out.normal = (basis * (Vec3::from_array(v.normal) / scale))
                .normalize_or(Vec3::Y)
                .to_array();
            let tangent =
                (basis * (Vec3::new(v.tangent[0], v.tangent[1], v.tangent[2]) * scale)).normalize_or(Vec3::X);
            out.tangent = [tangent.x, tangent.y, tangent.z, v.tangent[3]];
            let size = scale.max_element();
            out.uv = [v.uv[0] * size, v.uv[1] * size];
            for (channel, t) in out.color.iter_mut().zip(tint) {
                *channel *= t;
            }
            self.vertices.push(out);
        }
        self.indices.extend(other.indices.iter().map(|i| i + base));
    }
}

/// Repeatable stream of values in 0..1.
pub struct Dice {
    seed: u32,
    next: i32,
}

impl Dice {
    /// A stream for `seed`.
    pub fn new(seed: u32) -> Self {
        Self { seed, next: 0 }
    }

    /// The next value in 0..1.
    pub fn roll(&mut self) -> f32 {
        self.next += 1;
        hash2(self.next, 7, self.seed)
    }

    /// The next value in `lo..hi`.
    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.roll()
    }

    /// A uniformly distributed unit vector.
    pub fn direction(&mut self) -> Vec3 {
        let y = self.range(-1.0, 1.0);
        let (s, c) = self.range(0.0, std::f32::consts::TAU).sin_cos();
        let r = (1.0 - y * y).max(0.0).sqrt();
        Vec3::new(r * c, y, r * s)
    }
}

fn icosphere(subdivisions: u32) -> (Vec<Vec3>, Vec<[u32; 3]>) {
    let t = (1.0 + 5.0_f32.sqrt()) * 0.5;
    let mut points: Vec<Vec3> = [
        [-1.0, t, 0.0],
        [1.0, t, 0.0],
        [-1.0, -t, 0.0],
        [1.0, -t, 0.0],
        [0.0, -1.0, t],
        [0.0, 1.0, t],
        [0.0, -1.0, -t],
        [0.0, 1.0, -t],
        [t, 0.0, -1.0],
        [t, 0.0, 1.0],
        [-t, 0.0, -1.0],
        [-t, 0.0, 1.0],
    ]
    .iter()
    .map(|p| Vec3::from_array(*p).normalize())
    .collect();
    let mut faces: Vec<[u32; 3]> = vec![
        [0, 11, 5],
        [0, 5, 1],
        [0, 1, 7],
        [0, 7, 10],
        [0, 10, 11],
        [1, 5, 9],
        [5, 11, 4],
        [11, 10, 2],
        [10, 7, 6],
        [7, 1, 8],
        [3, 9, 4],
        [3, 4, 2],
        [3, 2, 6],
        [3, 6, 8],
        [3, 8, 9],
        [4, 9, 5],
        [2, 4, 11],
        [6, 2, 10],
        [8, 6, 7],
        [9, 8, 1],
    ];
    for _ in 0..subdivisions {
        let mut middles: HashMap<(u32, u32), u32> = HashMap::new();
        let mut split = Vec::with_capacity(faces.len() * 4);
        for [a, b, c] in faces {
            let mut middle = |i: u32, j: u32| {
                *middles.entry((i.min(j), i.max(j))).or_insert_with(|| {
                    points.push(((points[i as usize] + points[j as usize]) * 0.5).normalize());
                    points.len() as u32 - 1
                })
            };
            let (ab, bc, ca) = (middle(a, b), middle(b, c), middle(c, a));
            split.extend([[a, ab, ca], [b, bc, ab], [c, ca, bc], [ab, bc, ca]]);
        }
        faces = split;
    }
    (points, faces)
}

fn noise3(p: Vec3, frequency: f32, octaves: u32, seed: u32) -> f32 {
    let (mut sum, mut weight, mut total, mut f) = (0.0, 1.0, 0.0, frequency);
    for octave in 0..octaves {
        // An offset per octave keeps the lattice points of the octaves apart.
        let q = p * f + Vec3::splat(17.3 * octave as f32);
        sum += weight * (value_noise3(q.x, q.y, q.z, seed ^ (octave * 977)) * 2.0 - 1.0);
        total += weight;
        weight *= 0.52;
        f *= 2.07;
    }
    sum / total
}

/// Shape of a boulder.
#[derive(Clone, Copy)]
pub struct Shape {
    /// Icosahedron subdivisions (6 is 82k triangles).
    pub subdivisions: u32,
    /// Random planes that cut facets.
    pub cuts: u32,
    /// Depth of the noise relief relative to the radius.
    pub relief: f32,
    /// Texture repeats per metre at scale 1.
    pub uv_scale: f32,
}

/// A rock of about unit radius. `texel` coordinates come from the dominant axis of each face.
pub fn boulder(seed: u32, shape: Shape) -> Mesh {
    let mut dice = Dice::new(seed);
    let (mut points, faces) = icosphere(shape.subdivisions);
    let planes: Vec<(Vec3, f32)> = (0..shape.cuts)
        .map(|_| (dice.direction(), dice.range(0.62, 0.90)))
        .collect();
    for p in &mut points {
        let direction = *p;
        let warped = direction + direction * 0.22 * noise3(direction, 1.3, 2, seed ^ 0x51);
        let mut q = warped;
        for (normal, offset) in &planes {
            let over = q.dot(*normal) - offset;
            if over > 0.0 {
                // A sliver of the excess stays, which rounds the facet as weathering does.
                q -= *normal * over * 0.93;
            }
        }
        let coarse = noise3(q, 2.6, 5, seed ^ 0x77);
        let cracks = 1.0 - (noise3(q, 3.4, 3, seed ^ 0x99).abs() * 7.0).min(1.0);
        *p = q + direction * shape.relief * (coarse - 0.35 * cracks.powi(3));
    }
    finish(&points, &faces, shape.uv_scale, seed)
}

/// Smooth normals, box-projected texture coordinates with their tangents, and a slow tone drift.
fn finish(points: &[Vec3], faces: &[[u32; 3]], uv_scale: f32, seed: u32) -> Mesh {
    let mut normals = vec![Vec3::ZERO; points.len()];
    for [a, b, c] in faces {
        let (pa, pb, pc) = (points[*a as usize], points[*b as usize], points[*c as usize]);
        let area = (pb - pa).cross(pc - pa);
        for i in [a, b, c] {
            normals[*i as usize] += area;
        }
    }
    // Every rock shows its own part of the texture.
    let shift = [hash2(seed as i32, 1, 0x61), hash2(seed as i32, 2, 0x61)];
    let mut mesh = Mesh::default();
    let mut slots: HashMap<(u32, u8), u32> = HashMap::new();
    for face in faces {
        let facing: Vec3 = face
            .iter()
            .map(|i| normals[*i as usize].normalize_or(Vec3::Y))
            .sum();
        let a = facing.abs();
        let axis: u8 = if a.y >= a.x && a.y >= a.z {
            1
        } else if a.x >= a.z {
            0
        } else {
            2
        };
        for i in face {
            let slot = *slots.entry((*i, axis)).or_insert_with(|| {
                let p = points[*i as usize];
                let n = normals[*i as usize].normalize_or(Vec3::Y);
                let (uv, along) = match axis {
                    0 => ([p.z, p.y], Vec3::Z),
                    1 => ([p.x, p.z], Vec3::X),
                    _ => ([p.x, p.y], Vec3::X),
                };
                let along = (along - n * along.dot(n)).normalize_or(Vec3::X);
                let up = if axis == 1 { Vec3::Z } else { Vec3::Y };
                // V grows upward here, and the maps' green points toward −V.
                let sign = if n.cross(along).dot(up) >= 0.0 { -1.0 } else { 1.0 };
                let mut v = LabVertex::from_pos_normal_uv(
                    p.to_array(),
                    n.to_array(),
                    [uv[0] * uv_scale + shift[0], uv[1] * uv_scale + shift[1]],
                );
                v.tangent = [along.x, along.y, along.z, sign];
                let tone = 1.0 + 0.16 * noise3(p, 1.7, 3, seed ^ 0x33);
                v.color = [tone, tone * 0.99, tone * 0.97, 1.0];
                mesh.vertices.push(v);
                mesh.vertices.len() as u32 - 1
            });
            mesh.indices.push(slot);
        }
    }
    mesh
}

/// A dressed stone block with worn edges, `half` its half extents (metres). `cuts` random planes
/// break pieces off it; the relief only goes inward, so the block never leaves its collider.
pub fn stone_block(half: Vec3, seed: u32, cuts: u32, uv_scale: f32) -> Mesh {
    let mut dice = Dice::new(seed);
    let smallest = half.min_element();
    let edge = (smallest * 0.32).min(0.032);
    let core = half - Vec3::splat(edge);
    let planes: Vec<(Vec3, f32)> = (0..cuts)
        .map(|_| {
            let normal = dice.direction();
            let support = normal.abs().dot(half);
            (normal, support * dice.range(0.42, 0.80))
        })
        .collect();
    let spacing = (smallest * 0.16).max(0.004);
    let steps = (half * 2.0 / spacing)
        .ceil()
        .clamp(Vec3::splat(4.0), Vec3::splat(40.0));
    let (mut points, mut faces) = (Vec::new(), Vec::new());
    let mut welded: HashMap<[i32; 3], u32> = HashMap::new();
    for (u, v, w) in [(0, 1, 2), (1, 2, 0), (2, 0, 1)] {
        for side in [-1.0_f32, 1.0] {
            let (nu, nv) = (steps[u] as i32, steps[v] as i32);
            let mut corner = |i: i32, j: i32| {
                let mut key = [0; 3];
                key[u] = i;
                key[v] = j;
                key[w] = if side > 0.0 { steps[w] as i32 } else { 0 };
                *welded.entry(key).or_insert_with(|| {
                    let t = Vec3::new(key[0] as f32, key[1] as f32, key[2] as f32) / steps;
                    let on_box = half * (t * 2.0 - Vec3::ONE);
                    let inner = on_box.clamp(-core, core);
                    let outward = (on_box - inner).normalize_or(Vec3::Y);
                    let mut p = inner + outward * edge;
                    let q = p / smallest;
                    let wear = 0.5 + 0.5 * noise3(q, 1.1, 5, seed ^ 0x2b);
                    let pits = (noise3(q, 5.0, 3, seed ^ 0x3c) - 0.25).max(0.0);
                    p -= outward * (smallest * (0.10 * wear + 0.12 * pits)).min(0.028);
                    for (normal, offset) in &planes {
                        let over = p.dot(*normal) - offset * (1.0 + 0.10 * noise3(q, 1.9, 4, seed ^ 0x4d));
                        if over > 0.0 {
                            p -= *normal * over;
                        }
                    }
                    points.push(p);
                    points.len() as u32 - 1
                })
            };
            for i in 0..nu {
                for j in 0..nv {
                    let (a, b, c, d) = (
                        corner(i, j),
                        corner(i + 1, j),
                        corner(i + 1, j + 1),
                        corner(i, j + 1),
                    );
                    if side > 0.0 {
                        faces.extend([[a, b, c], [a, c, d]]);
                    } else {
                        faces.extend([[a, c, b], [a, d, c]]);
                    }
                }
            }
        }
    }
    finish(&points, &faces, uv_scale, seed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boulder_is_finite_and_close_to_unit_radius() {
        let rock = boulder(
            3,
            Shape {
                subdivisions: 3,
                cuts: 9,
                relief: 0.08,
                uv_scale: 0.8,
            },
        );
        assert_eq!(rock.indices.len(), 20 * 64 * 3);
        for v in &rock.vertices {
            let r = Vec3::from_array(v.position).length();
            assert!((0.4..1.5).contains(&r), "radius {r}");
            assert!((Vec3::from_array(v.normal).length() - 1.0).abs() < 1e-3);
        }
    }

    #[test]
    fn a_stone_block_stays_inside_its_collider_and_faces_outward() {
        let half = Vec3::new(0.2, 0.09, 0.11);
        let block = stone_block(half, 9, 0, 1.0);
        for v in &block.vertices {
            let p = Vec3::from_array(v.position).abs();
            assert!(p.cmple(half + Vec3::splat(1e-3)).all(), "{p} leaves {half}");
        }
        let volume: f32 = block
            .indices
            .chunks_exact(3)
            .map(|t| {
                let p = |i: usize| Vec3::from_array(block.vertices[t[i] as usize].position);
                p(0).dot(p(1).cross(p(2))) / 6.0
            })
            .sum();
        assert!(volume > 0.75 * 8.0 * half.x * half.y * half.z, "volume {volume}");
    }
}
