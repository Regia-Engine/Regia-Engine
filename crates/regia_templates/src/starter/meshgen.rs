// SPDX-License-Identifier: MPL-2.0
//! The starter pack's primitive meshes (`docs/specs/61` § 4.1) and a minimal glTF 2.0 binary
//! (GLB) writer.
//!
//! Units are meters, +Y is up and triangles wind counter-clockwise seen from outside (the glTF
//! front face). Texture coordinates are in meters too (one texture repeat per meter), so every
//! primitive shows the same texel density as the starter materials. Angles come from a fixed
//! Taylor series in `f64` (only `+ - * /`), so the vertex data is bit-identical on every platform.

/// The constant pi.
const PI: f64 = std::f64::consts::PI;

/// Sine and cosine of `a` by Taylor series after reduction to `[-pi, pi]`: 24 terms, accurate to
/// the last `f64` bits there, using only `+ - * /`.
#[must_use]
pub(crate) fn sin_cos(a: f64) -> (f64, f64) {
    let two_pi = 2.0 * PI;
    let mut x = a - (a / two_pi).round() * two_pi;
    if x > PI {
        x -= two_pi;
    }
    let x2 = x * x;
    let mut sin = 0.0;
    let mut cos = 0.0;
    let mut term_s = x;
    let mut term_c = 1.0;
    for k in 0..24 {
        sin += term_s;
        cos += term_c;
        let k = f64::from(k);
        term_s *= -x2 / ((2.0 * k + 2.0) * (2.0 * k + 3.0));
        term_c *= -x2 / ((2.0 * k + 1.0) * (2.0 * k + 2.0));
    }
    (sin, cos)
}

/// A triangle mesh being built.
#[derive(Debug, Clone, Default)]
pub(crate) struct Mesh {
    /// Vertex positions.
    pub positions: Vec<[f32; 3]>,
    /// Unit vertex normals.
    pub normals: Vec<[f32; 3]>,
    /// Texture coordinates (meters).
    pub uvs: Vec<[f32; 2]>,
    /// Triangle indices, counter-clockwise from outside.
    pub indices: Vec<u32>,
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn normalize(a: [f32; 3]) -> [f32; 3] {
    let len = dot(a, a).sqrt();
    if len <= 1e-12 {
        return [0.0, 1.0, 0.0];
    }
    [a[0] / len, a[1] / len, a[2] / len]
}

impl Mesh {
    fn vertex(&mut self, p: [f32; 3], n: [f32; 3], uv: [f32; 2]) -> u32 {
        let i = self.positions.len() as u32;
        self.positions.push(p);
        self.normals.push(normalize(n));
        self.uvs.push(uv);
        i
    }

    /// A flat quad `a b c d` (counter-clockwise from the side `n` points to).
    fn quad(&mut self, p: [[f32; 3]; 4], n: [f32; 3], uv: [[f32; 2]; 4]) {
        let base = self.positions.len() as u32;
        for (pk, uvk) in p.into_iter().zip(uv) {
            self.vertex(pk, n, uvk);
        }
        self.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    /// A grid of `cols + 1` by `rows + 1` vertices from `f(col, row)`, stitched into quads whose
    /// winding follows increasing col then row.
    fn grid(&mut self, cols: u32, rows: u32, f: &dyn Fn(u32, u32) -> ([f32; 3], [f32; 3], [f32; 2])) {
        let base = self.positions.len() as u32;
        for r in 0..=rows {
            for c in 0..=cols {
                let (p, n, uv) = f(c, r);
                self.vertex(p, n, uv);
            }
        }
        let stride = cols + 1;
        for r in 0..rows {
            for c in 0..cols {
                let i = base + r * stride + c;
                self.indices
                    .extend_from_slice(&[i, i + stride, i + 1, i + 1, i + stride, i + stride + 1]);
            }
        }
    }

    /// Per-vertex tangents (xyz, handedness w) for the glTF convention: the bitangent
    /// `cross(normal, tangent) * w` points toward decreasing v, the normal map's +Y. Triangle
    /// tangents are accumulated per vertex in index order and orthogonalized against the normal.
    #[must_use]
    pub(crate) fn tangents(&self) -> Vec<[f32; 4]> {
        let n = self.positions.len();
        let mut tan = vec![[0.0_f32; 3]; n];
        let mut bit = vec![[0.0_f32; 3]; n];
        for tri in self.indices.as_chunks::<3>().0 {
            let [a, b, c] = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
            let e1 = sub(self.positions[b], self.positions[a]);
            let e2 = sub(self.positions[c], self.positions[a]);
            let (du1, dv1) = (
                self.uvs[b][0] - self.uvs[a][0],
                -(self.uvs[b][1] - self.uvs[a][1]),
            );
            let (du2, dv2) = (
                self.uvs[c][0] - self.uvs[a][0],
                -(self.uvs[c][1] - self.uvs[a][1]),
            );
            let det = du1 * dv2 - du2 * dv1;
            if det.abs() < 1e-12 {
                continue;
            }
            let r = 1.0 / det;
            let t = [
                (e1[0] * dv2 - e2[0] * dv1) * r,
                (e1[1] * dv2 - e2[1] * dv1) * r,
                (e1[2] * dv2 - e2[2] * dv1) * r,
            ];
            let bt = [
                (e2[0] * du1 - e1[0] * du2) * r,
                (e2[1] * du1 - e1[1] * du2) * r,
                (e2[2] * du1 - e1[2] * du2) * r,
            ];
            for v in [a, b, c] {
                for (acc, x) in tan[v].iter_mut().zip(t) {
                    *acc += x;
                }
                for (acc, x) in bit[v].iter_mut().zip(bt) {
                    *acc += x;
                }
            }
        }
        (0..n)
            .map(|v| {
                let nrm = self.normals[v];
                let t = tan[v];
                let d = dot(nrm, t);
                let mut o = [t[0] - nrm[0] * d, t[1] - nrm[1] * d, t[2] - nrm[2] * d];
                if dot(o, o) < 1e-12 {
                    // No usable UV gradient here (a pole or degenerate fan): any perpendicular.
                    let axis = if nrm[0].abs() < 0.9 {
                        [1.0, 0.0, 0.0]
                    } else {
                        [0.0, 0.0, 1.0]
                    };
                    o = cross(cross(nrm, axis), nrm);
                }
                let o = normalize(o);
                let w = if dot(cross(nrm, o), bit[v]) < 0.0 {
                    -1.0
                } else {
                    1.0
                };
                [o[0], o[1], o[2], w]
            })
            .collect()
    }
}

/// An axis-aligned box of size `w` x `h` x `d` centered on the origin.
#[must_use]
pub(crate) fn cube(w: f32, h: f32, d: f32) -> Mesh {
    let (x, y, z) = (w * 0.5, h * 0.5, d * 0.5);
    let mut m = Mesh::default();
    // +Z, -Z, +X, -X, +Y, -Y; corners counter-clockwise from outside, uv origin top-left.
    m.quad(
        [[-x, -y, z], [x, -y, z], [x, y, z], [-x, y, z]],
        [0.0, 0.0, 1.0],
        [[0.0, h], [w, h], [w, 0.0], [0.0, 0.0]],
    );
    m.quad(
        [[x, -y, -z], [-x, -y, -z], [-x, y, -z], [x, y, -z]],
        [0.0, 0.0, -1.0],
        [[0.0, h], [w, h], [w, 0.0], [0.0, 0.0]],
    );
    m.quad(
        [[x, -y, z], [x, -y, -z], [x, y, -z], [x, y, z]],
        [1.0, 0.0, 0.0],
        [[0.0, h], [d, h], [d, 0.0], [0.0, 0.0]],
    );
    m.quad(
        [[-x, -y, -z], [-x, -y, z], [-x, y, z], [-x, y, -z]],
        [-1.0, 0.0, 0.0],
        [[0.0, h], [d, h], [d, 0.0], [0.0, 0.0]],
    );
    m.quad(
        [[-x, y, z], [x, y, z], [x, y, -z], [-x, y, -z]],
        [0.0, 1.0, 0.0],
        [[0.0, d], [w, d], [w, 0.0], [0.0, 0.0]],
    );
    m.quad(
        [[-x, -y, -z], [x, -y, -z], [x, -y, z], [-x, -y, z]],
        [0.0, -1.0, 0.0],
        [[0.0, d], [w, d], [w, 0.0], [0.0, 0.0]],
    );
    m
}

/// A flat `size` x `size` floor in the XZ plane facing +Y, split into `cells` x `cells` quads.
#[must_use]
pub(crate) fn plane(size: f32, cells: u32) -> Mesh {
    let mut m = Mesh::default();
    let step = size / cells as f32;
    let half = size * 0.5;
    m.grid(cells, cells, &|c, r| {
        let x = -half + c as f32 * step;
        let z = -half + r as f32 * step;
        ([x, 0.0, z], [0.0, 1.0, 0.0], [x + half, z + half])
    });
    m
}

/// A UV sphere of `radius` with `segments` around and `rings` from pole to pole.
#[must_use]
pub(crate) fn sphere(radius: f32, segments: u32, rings: u32) -> Mesh {
    let mut m = Mesh::default();
    let around = (2.0 * PI * f64::from(radius)).round().max(1.0) as f32;
    let length = (PI * f64::from(radius)) as f32;
    m.grid(segments, rings, &|c, r| {
        let (st, ct) = sin_cos(PI * f64::from(r) / f64::from(rings));
        let (sp, cp) = sin_cos(-2.0 * PI * f64::from(c) / f64::from(segments));
        let n = [(st * cp) as f32, ct as f32, (st * sp) as f32];
        let p = [n[0] * radius, n[1] * radius, n[2] * radius];
        let uv = [
            around * c as f32 / segments as f32,
            length * r as f32 / rings as f32,
        ];
        (p, n, uv)
    });
    m
}

/// A capsule along +Y: a cylinder of `radius` and total `height` (tip to tip) with hemispherical
/// ends; `segments` around, `cap_rings` per hemisphere.
#[must_use]
pub(crate) fn capsule(radius: f32, height: f32, segments: u32, cap_rings: u32) -> Mesh {
    let mut m = Mesh::default();
    let half_body = (height * 0.5 - radius).max(0.0);
    let around = (2.0 * PI * f64::from(radius)).round().max(1.0) as f32;
    let cap_len = (PI * 0.5 * f64::from(radius)) as f32;
    // Rows: top cap (0..=cap_rings), body (one more row), bottom cap; v measured along the surface.
    let rows = cap_rings * 2 + 1;
    m.grid(segments, rows, &|c, r| {
        let (sp, cp) = sin_cos(-2.0 * PI * f64::from(c) / f64::from(segments));
        let (theta, y_off, v) = if r <= cap_rings {
            let t = f64::from(r) / f64::from(cap_rings);
            (0.5 * PI * t, half_body, cap_len * t as f32)
        } else {
            let t = f64::from(r - cap_rings - 1) / f64::from(cap_rings);
            (
                0.5 * PI + 0.5 * PI * t,
                -half_body,
                cap_len + 2.0 * half_body + cap_len * t as f32,
            )
        };
        let (st, ct) = sin_cos(theta);
        let n = [(st * cp) as f32, ct as f32, (st * sp) as f32];
        let p = [n[0] * radius, n[1] * radius + y_off, n[2] * radius];
        (p, n, [around * c as f32 / segments as f32, v])
    });
    m
}

/// A closed cylinder along +Y of `radius` and `height`, centered on the origin, with `segments`
/// around.
#[must_use]
pub(crate) fn cylinder(radius: f32, height: f32, segments: u32) -> Mesh {
    let mut m = Mesh::default();
    let around = (2.0 * PI * f64::from(radius)).round().max(1.0) as f32;
    let h = height * 0.5;
    let ring = |c: u32| {
        let (s, co) = sin_cos(-2.0 * PI * f64::from(c) / f64::from(segments));
        (co as f32, s as f32)
    };
    m.grid(segments, 1, &|c, r| {
        let (x, z) = ring(c);
        let y = if r == 0 { h } else { -h };
        (
            [x * radius, y, z * radius],
            [x, 0.0, z],
            [around * c as f32 / segments as f32, height - (y + h)],
        )
    });
    for (y, ny) in [(h, 1.0_f32), (-h, -1.0_f32)] {
        let center = m.vertex([0.0, y, 0.0], [0.0, ny, 0.0], [radius, radius]);
        let first = m.positions.len() as u32;
        for c in 0..segments {
            let (x, z) = ring(c);
            m.vertex(
                [x * radius, y, z * radius],
                [0.0, ny, 0.0],
                [radius + x * radius, radius + z * radius],
            );
        }
        for c in 0..segments {
            let a = first + c;
            let b = first + (c + 1) % segments;
            // The ring turns from +X toward -Z, counter-clockwise seen from +Y, so the top cap
            // takes (center, a, b) and the bottom (center, b, a).
            if ny > 0.0 {
                m.indices.extend_from_slice(&[center, a, b]);
            } else {
                m.indices.extend_from_slice(&[center, b, a]);
            }
        }
    }
    m
}

/// A straight flight of `steps` steps, `width` wide, each `rise` high and `run` deep, climbing
/// toward -Z from the origin; a solid block under the treads.
#[must_use]
pub(crate) fn stairs(width: f32, steps: u32, rise: f32, run: f32) -> Mesh {
    let mut m = Mesh::default();
    let x = width * 0.5;
    let depth = run * steps as f32;
    for s in 0..steps {
        let y0 = rise * s as f32;
        let y1 = y0 + rise;
        let z0 = -run * s as f32;
        let z1 = z0 - run;
        // Riser (+Z face) and tread (+Y face).
        m.quad(
            [[-x, y0, z0], [x, y0, z0], [x, y1, z0], [-x, y1, z0]],
            [0.0, 0.0, 1.0],
            [[0.0, -y0], [width, -y0], [width, -y1], [0.0, -y1]],
        );
        m.quad(
            [[-x, y1, z0], [x, y1, z0], [x, y1, z1], [-x, y1, z1]],
            [0.0, 1.0, 0.0],
            [[0.0, -z0], [width, -z0], [width, -z1], [0.0, -z1]],
        );
        // Side faces of this step's column, from the floor to the tread.
        m.quad(
            [[x, 0.0, z0], [x, 0.0, z1], [x, y1, z1], [x, y1, z0]],
            [1.0, 0.0, 0.0],
            [[-z0, -0.0], [-z1, -0.0], [-z1, -y1], [-z0, -y1]],
        );
        m.quad(
            [[-x, 0.0, z1], [-x, 0.0, z0], [-x, y1, z0], [-x, y1, z1]],
            [-1.0, 0.0, 0.0],
            [[-z1, -0.0], [-z0, -0.0], [-z0, -y1], [-z1, -y1]],
        );
    }
    let top = rise * steps as f32;
    m.quad(
        [
            [x, 0.0, -depth],
            [-x, 0.0, -depth],
            [-x, top, -depth],
            [x, top, -depth],
        ],
        [0.0, 0.0, -1.0],
        [[0.0, 0.0], [width, 0.0], [width, -top], [0.0, -top]],
    );
    m.quad(
        [[-x, 0.0, -depth], [x, 0.0, -depth], [x, 0.0, 0.0], [-x, 0.0, 0.0]],
        [0.0, -1.0, 0.0],
        [[0.0, depth], [width, depth], [width, 0.0], [0.0, 0.0]],
    );
    m
}

/// A wedge ramp `width` wide and `length` long rising to `height` toward -Z from the origin.
#[must_use]
pub(crate) fn ramp(width: f32, length: f32, height: f32) -> Mesh {
    let mut m = Mesh::default();
    let x = width * 0.5;
    let slope = (length * length + height * height).sqrt();
    let n = normalize([0.0, length, height]);
    m.quad(
        [
            [-x, 0.0, 0.0],
            [x, 0.0, 0.0],
            [x, height, -length],
            [-x, height, -length],
        ],
        n,
        [[0.0, slope], [width, slope], [width, 0.0], [0.0, 0.0]],
    );
    m.quad(
        [
            [x, 0.0, -length],
            [-x, 0.0, -length],
            [-x, height, -length],
            [x, height, -length],
        ],
        [0.0, 0.0, -1.0],
        [[0.0, 0.0], [width, 0.0], [width, -height], [0.0, -height]],
    );
    m.quad(
        [
            [-x, 0.0, -length],
            [x, 0.0, -length],
            [x, 0.0, 0.0],
            [-x, 0.0, 0.0],
        ],
        [0.0, -1.0, 0.0],
        [[0.0, length], [width, length], [width, 0.0], [0.0, 0.0]],
    );
    // Two triangular sides.
    for (sx, nx) in [(x, 1.0_f32), (-x, -1.0_f32)] {
        let a = m.vertex([sx, 0.0, 0.0], [nx, 0.0, 0.0], [0.0, 0.0]);
        let b = m.vertex([sx, 0.0, -length], [nx, 0.0, 0.0], [length * nx, 0.0]);
        let c = m.vertex([sx, height, -length], [nx, 0.0, 0.0], [length * nx, -height]);
        if nx > 0.0 {
            m.indices.extend_from_slice(&[a, b, c]);
        } else {
            m.indices.extend_from_slice(&[a, c, b]);
        }
    }
    m
}

/// A round arch in the XY plane, `depth` thick along Z and centered on it: outer block
/// `2 * half_width` wide and `height` tall, a semicircular opening of `radius` whose springing
/// line is at `spring`. The face is a strip between the opening's outline and the outer outline,
/// paired along rays from the arc's center; outer corners are included as rays, so the face
/// covers the block exactly.
#[must_use]
pub(crate) fn arch(half_width: f32, height: f32, radius: f32, spring: f32, depth: f32) -> Mesh {
    // Outer outline points above the springing line, from the right side up, across the top and
    // down the left side; the inner points are their rays from the arc center at `radius`.
    let mut outer: Vec<[f32; 2]> = Vec::new();
    let side_steps = 4;
    let top_steps = 12;
    for i in 0..side_steps {
        outer.push([
            half_width,
            spring + (height - spring) * i as f32 / side_steps as f32,
        ]);
    }
    for i in 0..top_steps {
        outer.push([
            half_width - 2.0 * half_width * i as f32 / top_steps as f32,
            height,
        ]);
    }
    for i in 0..=side_steps {
        outer.push([
            -half_width,
            height - (height - spring) * i as f32 / side_steps as f32,
        ]);
    }
    let inner: Vec<[f32; 2]> = outer
        .iter()
        .map(|p| {
            let (dx, dy) = (p[0], p[1] - spring);
            let len = (dx * dx + dy * dy).sqrt();
            [dx / len * radius, spring + dy / len * radius]
        })
        .collect();
    let z = depth * 0.5;
    let mut m = Mesh::default();
    // Front (+Z) and back (-Z) faces: legs plus the arc strip.
    for (zf, nz) in [(z, 1.0_f32), (-z, -1.0_f32)] {
        let tri = |m: &mut Mesh, a: [f32; 2], b: [f32; 2], c: [f32; 2]| {
            let n = [0.0, 0.0, nz];
            let uv = |p: [f32; 2]| [p[0] * nz, -p[1]];
            let ia = m.vertex([a[0], a[1], zf], n, uv(a));
            let ib = m.vertex([b[0], b[1], zf], n, uv(b));
            let ic = m.vertex([c[0], c[1], zf], n, uv(c));
            // (a, b, c) is counter-clockwise in XY; the back face reverses it.
            if nz > 0.0 {
                m.indices.extend_from_slice(&[ia, ib, ic]);
            } else {
                m.indices.extend_from_slice(&[ia, ic, ib]);
            }
        };
        for (x0, x1) in [(radius, half_width), (-half_width, -radius)] {
            tri(&mut m, [x0, 0.0], [x1, 0.0], [x1, spring]);
            tri(&mut m, [x0, 0.0], [x1, spring], [x0, spring]);
        }
        for i in 0..outer.len() - 1 {
            tri(&mut m, inner[i], outer[i], outer[i + 1]);
            tri(&mut m, inner[i], outer[i + 1], inner[i + 1]);
        }
    }
    // Side walls: outer right, top, left (flat), the two feet, the leg reveals, the intrados.
    let wall = |m: &mut Mesh, a: [f32; 2], b: [f32; 2], na: [f32; 2], nb: [f32; 2], ua: f32, ub: f32| {
        let i0 = m.vertex([a[0], a[1], z], [na[0], na[1], 0.0], [ua, 0.0]);
        let i1 = m.vertex([b[0], b[1], z], [nb[0], nb[1], 0.0], [ub, 0.0]);
        let i2 = m.vertex([b[0], b[1], -z], [nb[0], nb[1], 0.0], [ub, depth]);
        let i3 = m.vertex([a[0], a[1], -z], [na[0], na[1], 0.0], [ua, depth]);
        m.indices.extend_from_slice(&[i0, i3, i2, i0, i2, i1]);
    };
    let edge_normal = |a: [f32; 2], b: [f32; 2]| {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len = (dx * dx + dy * dy).sqrt();
        [dy / len, -dx / len]
    };
    // The outline counter-clockwise in XY (outside on the right of each edge's normal).
    let outline: [([f32; 2], [f32; 2]); 7] = [
        ([radius, 0.0], [half_width, 0.0]),
        ([half_width, 0.0], [half_width, height]),
        ([half_width, height], [-half_width, height]),
        ([-half_width, height], [-half_width, 0.0]),
        ([-half_width, 0.0], [-radius, 0.0]),
        ([-radius, 0.0], [-radius, spring]),
        ([radius, spring], [radius, 0.0]),
    ];
    for (a, b) in outline {
        let n = edge_normal(a, b);
        let len = ((b[0] - a[0]) * (b[0] - a[0]) + (b[1] - a[1]) * (b[1] - a[1])).sqrt();
        wall(&mut m, a, b, n, n, 0.0, len);
    }
    // Intrados: from the left springing point over the top to the right, normals toward the center.
    let mut u = 0.0;
    for i in (0..inner.len() - 1).rev() {
        let (a, b) = (inner[i + 1], inner[i]);
        let na = [-a[0] / radius, -(a[1] - spring) / radius];
        let nb = [-b[0] / radius, -(b[1] - spring) / radius];
        let len = ((b[0] - a[0]) * (b[0] - a[0]) + (b[1] - a[1]) * (b[1] - a[1])).sqrt();
        wall(&mut m, a, b, na, nb, u, u + len);
        u += len;
    }
    m
}

fn push_f32s(bin: &mut Vec<u8>, values: impl Iterator<Item = f32>) {
    for v in values {
        bin.extend_from_slice(&v.to_le_bytes());
    }
}

/// Writes `mesh` as a GLB (glTF 2.0 binary): one buffer holding positions, normals, tangents,
/// texture coordinates and `u32` indices, one mesh, one node, one scene. `name` names the mesh
/// and node; `generator` and `copyright` go in the `asset` block. Floats in the JSON use Rust's
/// shortest round-trip formatting, so the bytes are stable.
#[must_use]
pub(crate) fn write_glb(mesh: &Mesh, name: &str, generator: &str, copyright: &str) -> Vec<u8> {
    let tangents = mesh.tangents();
    let count = mesh.positions.len();
    let mut bin = Vec::new();
    push_f32s(&mut bin, mesh.positions.iter().flat_map(|p| p.iter().copied()));
    let normal_off = bin.len();
    push_f32s(&mut bin, mesh.normals.iter().flat_map(|p| p.iter().copied()));
    let tangent_off = bin.len();
    push_f32s(&mut bin, tangents.iter().flat_map(|p| p.iter().copied()));
    let uv_off = bin.len();
    push_f32s(&mut bin, mesh.uvs.iter().flat_map(|p| p.iter().copied()));
    let index_off = bin.len();
    for i in &mesh.indices {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    let mut min = [f32::MAX; 3];
    let mut max = [f32::MIN; 3];
    for p in &mesh.positions {
        for ((lo, hi), x) in min.iter_mut().zip(max.iter_mut()).zip(p) {
            *lo = lo.min(*x);
            *hi = hi.max(*x);
        }
    }
    let f = |v: [f32; 3]| format!("[{:?},{:?},{:?}]", v[0], v[1], v[2]);
    let json = format!(
        concat!(
            "{{\"asset\":{{\"version\":\"2.0\",\"generator\":\"{gen}\",\"copyright\":\"{copy}\"}},",
            "\"scene\":0,\"scenes\":[{{\"nodes\":[0]}}],",
            "\"nodes\":[{{\"name\":\"{name}\",\"mesh\":0}}],",
            "\"meshes\":[{{\"name\":\"{name}\",\"primitives\":[{{\"attributes\":",
            "{{\"POSITION\":0,\"NORMAL\":1,\"TANGENT\":2,\"TEXCOORD_0\":3}},\"indices\":4,\"mode\":4}}]}}],",
            "\"accessors\":[",
            "{{\"bufferView\":0,\"componentType\":5126,\"count\":{count},\"type\":\"VEC3\",\"min\":{min},\"max\":{max}}},",
            "{{\"bufferView\":1,\"componentType\":5126,\"count\":{count},\"type\":\"VEC3\"}},",
            "{{\"bufferView\":2,\"componentType\":5126,\"count\":{count},\"type\":\"VEC4\"}},",
            "{{\"bufferView\":3,\"componentType\":5126,\"count\":{count},\"type\":\"VEC2\"}},",
            "{{\"bufferView\":4,\"componentType\":5125,\"count\":{icount},\"type\":\"SCALAR\"}}],",
            "\"bufferViews\":[",
            "{{\"buffer\":0,\"byteOffset\":0,\"byteLength\":{l0},\"target\":34962}},",
            "{{\"buffer\":0,\"byteOffset\":{o1},\"byteLength\":{l1},\"target\":34962}},",
            "{{\"buffer\":0,\"byteOffset\":{o2},\"byteLength\":{l2},\"target\":34962}},",
            "{{\"buffer\":0,\"byteOffset\":{o3},\"byteLength\":{l3},\"target\":34962}},",
            "{{\"buffer\":0,\"byteOffset\":{o4},\"byteLength\":{l4},\"target\":34963}}],",
            "\"buffers\":[{{\"byteLength\":{blen}}}]}}"
        ),
        gen = generator,
        copy = copyright,
        name = name,
        count = count,
        icount = mesh.indices.len(),
        min = f(min),
        max = f(max),
        l0 = normal_off,
        o1 = normal_off,
        l1 = tangent_off - normal_off,
        o2 = tangent_off,
        l2 = uv_off - tangent_off,
        o3 = uv_off,
        l3 = index_off - uv_off,
        o4 = index_off,
        l4 = bin.len() - index_off,
        blen = bin.len(),
    );
    let mut json = json.into_bytes();
    while json.len() % 4 != 0 {
        json.push(b' ');
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }
    let total = 12 + 8 + json.len() + 8 + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2_u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(b"JSON");
    out.extend_from_slice(&json);
    out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    out.extend_from_slice(b"BIN\0");
    out.extend_from_slice(&bin);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<(&'static str, Mesh)> {
        vec![
            ("cube", cube(1.0, 1.0, 1.0)),
            ("plane", plane(4.0, 4)),
            ("sphere", sphere(0.5, 32, 16)),
            ("capsule", capsule(0.5, 2.0, 32, 8)),
            ("cylinder", cylinder(0.5, 1.0, 32)),
            ("stairs", stairs(1.0, 6, 0.2, 0.3)),
            ("ramp", ramp(1.0, 2.0, 1.0)),
            ("arch", arch(1.0, 2.5, 0.6, 1.4, 0.5)),
        ]
    }

    #[test]
    fn sin_cos_matches_std_closely() {
        for i in -64..=64 {
            let a = f64::from(i) * 0.1;
            let (s, c) = sin_cos(a);
            assert!((s - a.sin()).abs() < 1e-12, "{a}");
            assert!((c - a.cos()).abs() < 1e-12, "{a}");
        }
    }

    /// Every triangle faces the way its vertex normals point (counter-clockwise from outside),
    /// and has area.
    #[test]
    fn primitives_wind_outward() {
        for (name, m) in all() {
            assert!(!m.indices.is_empty(), "{name}");
            for tri in m.indices.as_chunks::<3>().0 {
                let [a, b, c] = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
                let g = cross(
                    sub(m.positions[b], m.positions[a]),
                    sub(m.positions[c], m.positions[a]),
                );
                if dot(g, g) < 1e-14 {
                    // Pole rows of the UV sphere and capsule collapse to a point.
                    continue;
                }
                let n = [
                    m.normals[a][0] + m.normals[b][0] + m.normals[c][0],
                    m.normals[a][1] + m.normals[b][1] + m.normals[c][1],
                    m.normals[a][2] + m.normals[b][2] + m.normals[c][2],
                ];
                assert!(
                    dot(g, n) > 0.0,
                    "{name}: triangle {tri:?} winds against its normals"
                );
            }
        }
    }

    #[test]
    fn tangents_are_unit_and_perpendicular() {
        for (name, m) in all() {
            for (t, n) in m.tangents().iter().zip(&m.normals) {
                let v = [t[0], t[1], t[2]];
                assert!((dot(v, v) - 1.0).abs() < 1e-4, "{name}");
                assert!(dot(v, *n).abs() < 1e-4, "{name}");
                assert!(t[3] == 1.0 || t[3] == -1.0, "{name}");
            }
        }
    }

    #[test]
    fn glb_layout_is_valid() {
        let m = cube(1.0, 1.0, 1.0);
        let glb = write_glb(&m, "cube", "test", "test");
        assert_eq!(&glb[0..4], b"glTF");
        let total = u32::from_le_bytes([glb[8], glb[9], glb[10], glb[11]]) as usize;
        assert_eq!(total, glb.len());
        let json_len = u32::from_le_bytes([glb[12], glb[13], glb[14], glb[15]]) as usize;
        assert_eq!(json_len % 4, 0);
        let json = std::str::from_utf8(&glb[20..20 + json_len]).expect("utf8 json");
        assert!(json.contains("\"POSITION\":0"));
        let bin_len_at = 20 + json_len;
        let bin_len = u32::from_le_bytes([
            glb[bin_len_at],
            glb[bin_len_at + 1],
            glb[bin_len_at + 2],
            glb[bin_len_at + 3],
        ]) as usize;
        assert_eq!(&glb[bin_len_at + 4..bin_len_at + 8], b"BIN\0");
        assert_eq!(bin_len_at + 8 + bin_len, glb.len());
    }
}
