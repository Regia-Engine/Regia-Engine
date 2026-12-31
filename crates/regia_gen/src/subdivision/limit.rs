// SPDX-License-Identifier: MPL-2.0
//! Local ring refinement and stationary limit positions after finite creases decay.
//!
//! Each step only needs the center, edge neighbors and opposite quad corners.
//! The smooth stationary position mask is `(n² P + 4 sum E + sum D)/(n(n+5))`;
//! a persistent crease uses `(4P + E0 + E1)/6`, and a corner stays at P.
//! A persistent dart uses the stationary left eigenvector of the same refinement
//! equations: with center weight 1, nonsharp edge weights solve
//! `7 y_i - y_(i-1) - y_(i+1) = 20/n²`, with zero endpoint weights at the
//! sharp edge. The sharp edge weight is `10/(3n²) + (y_1+y_(n-1))/6`,
//! and diagonal weights are `1/(3n²) + (y_i+y_(i+1))/12`, omitting the
//! sharp edge weight from those sums. All weights are normalized together.
//! Tangent planes use 24 local steps after finite sharpness has decayed, followed
//! by fundamental Fourier projection on smooth rings and sine projection within
//! persistent crease sectors. The projection rejects slowly decaying higher modes.
//! Darts, single-face crease sectors and corners retain directional ring frames.
//! Each step
//! translates the ring to its new center, retaining small differences in f64 even
//! on meshes far from the origin. No whole-mesh limit tessellation is allocated.

use super::*;

struct Ring {
    center: Point,
    neighbors: Vec<Point>,
    diagonals: Vec<Point>,
    sharp: Vec<f64>,
    corner: f64,
    boundary: bool,
}
impl Ring {
    fn step(&mut self) {
        let n = self.diagonals.len();
        let faces: Vec<Point> = (0..n)
            .map(|i| {
                mul(
                    add(
                        add(self.neighbors[i], self.diagonals[i]),
                        self.neighbors[(i + 1) % self.neighbors.len()],
                    ),
                    0.25,
                )
            })
            .collect();
        let smooth = mul(
            add(
                average(faces.iter().copied(), n),
                average(self.neighbors.iter().copied(), self.neighbors.len()),
            ),
            1. / n as f64,
        );
        let delta = rules::vertex_point([0.; 3], smooth, self.corner, &self.neighbors, &self.sharp);
        let neighbors = self
            .neighbors
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                let midpoint = mul(p, 0.5);
                let point = if self.boundary && (i == 0 || i == n) {
                    midpoint
                } else {
                    let smooth = mul(add(add(p, faces[(i + n - 1) % n]), faces[i % n]), 0.25);
                    let blend = self.sharp[i].clamp(0., 1.);
                    add(mul(smooth, 1. - blend), mul(midpoint, blend))
                };
                sub(point, delta)
            })
            .collect();
        self.center = add(self.center, delta);
        self.neighbors = neighbors;
        self.diagonals = faces.into_iter().map(|p| sub(p, delta)).collect();
        self.sharp.iter_mut().for_each(|s| *s = rules::decay(*s));
        self.corner = rules::decay(self.corner);
    }
    fn tangent_frames(&self) -> Vec<(Point, Point)> {
        let n = self.diagonals.len();
        let count = self.neighbors.len();
        let mut frames: Vec<_> = (0..n)
            .map(|i| {
                let u = normalize(self.neighbors[i]);
                let normal = normalize(cross(u, normalize(self.neighbors[(i + 1) % count])));
                (u, normal)
            })
            .collect();
        if self.corner > 0. {
            return frames;
        }
        let sharp: Vec<_> = self
            .sharp
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| (s > 0.).then_some(i))
            .collect();
        if sharp.is_empty() && !self.boundary && n >= 3 {
            // The fundamental Fourier pair removes slowly decaying higher spatial modes.
            let phases: Vec<_> = (0..n)
                .map(|i| {
                    let angle = std::f64::consts::TAU * i as f64 / n as f64;
                    let (sin, cos) = regia_core::math::det::sin_cos(angle as f32);
                    (f64::from(sin), f64::from(cos))
                })
                .collect();
            let mut cosine = [0.; 3];
            let mut sine = [0.; 3];
            for (&p, &(sin, cos)) in self.neighbors.iter().zip(&phases) {
                cosine = add(cosine, mul(p, cos));
                sine = add(sine, mul(p, sin));
            }
            let normal = normalize(cross(cosine, sine));
            for (frame, &(sin, cos)) in frames.iter_mut().zip(&phases) {
                *frame = (normalize(add(mul(cosine, cos), mul(sine, sin))), normal);
            }
        } else if let [a, b] = sharp.as_slice() {
            let mut sectors = vec![(*a, b - a)];
            if !self.boundary {
                sectors.push((*b, n - (b - a)));
            }
            for (start, length) in sectors {
                if length <= 1 {
                    continue;
                }
                let along = sub(self.neighbors[start], self.neighbors[(start + length) % count]);
                let mut across = [0.; 3];
                for j in 1..length {
                    let angle = std::f64::consts::PI * j as f64 / length as f64;
                    let weight = f64::from(regia_core::math::det::sin(angle as f32));
                    across = add(across, mul(self.neighbors[(start + j) % count], weight));
                }
                let normal = normalize(cross(along, across));
                for j in 0..length {
                    let i = (start + j) % n;
                    let p = self.neighbors[(start + j) % count];
                    let component = p.iter().zip(normal).map(|(&a, b)| a * b).sum::<f64>();
                    frames[i] = (normalize(sub(p, mul(normal, component))), normal);
                }
            }
        }
        frames
    }

    fn position(&self) -> Point {
        let sharp: Vec<_> = self
            .sharp
            .iter()
            .enumerate()
            .filter_map(|(i, &s)| (s > 0.).then_some(i))
            .collect();
        if self.corner > 0. || sharp.len() >= 3 {
            return self.center;
        }
        if let [a, b] = sharp.as_slice() {
            return add(
                self.center,
                mul(add(self.neighbors[*a], self.neighbors[*b]), 1. / 6.),
            );
        }
        if let [sharp] = sharp.as_slice() {
            let (edge_weights, diagonal_weights, center_weight) = dart_weights(self.neighbors.len());
            let n = self.neighbors.len();
            let mut offset = [0.; 3];
            for (i, (&edge, &diagonal)) in edge_weights.iter().zip(&diagonal_weights).enumerate() {
                let slot = (i + sharp) % n;
                offset = add(offset, mul(self.neighbors[slot], edge));
                offset = add(offset, mul(self.diagonals[slot], diagonal));
            }
            // The ring's center is the origin for all neighbor and diagonal offsets.
            debug_assert!(center_weight > 0.);
            return add(self.center, offset);
        }
        let n = self.diagonals.len() as f64;
        let offset = mul(
            add(
                mul(self.neighbors.iter().copied().fold([0.; 3], add), 4.),
                self.diagonals.iter().copied().fold([0.; 3], add),
            ),
            1. / (n * (n + 5.)),
        );
        add(self.center, offset)
    }
}
// Thomas elimination of a positive definite tridiagonal system, specialized to 7/-1.
fn dart_weights(n: usize) -> (Vec<f64>, Vec<f64>, f64) {
    debug_assert!(n >= 2);
    let m = n - 1;
    let n2 = (n as f64) * (n as f64);
    let rhs = 20. / n2;
    let mut upper = vec![0.; m];
    let mut solved = vec![0.; m];
    for i in 0..m {
        let diagonal = 7. + if i == 0 { 0. } else { upper[i - 1] };
        upper[i] = if i + 1 < m { -1. / diagonal } else { 0. };
        solved[i] = (rhs + if i == 0 { 0. } else { solved[i - 1] }) / diagonal;
    }
    for i in (0..m - 1).rev() {
        solved[i] -= upper[i] * solved[i + 1];
    }
    let mut edges = Vec::with_capacity(n);
    edges.push(10. / (3. * n2) + (solved[0] + solved[m - 1]) / 6.);
    edges.extend(solved);
    let mut diagonals: Vec<f64> = (0..n)
        .map(|i| {
            let a = if i == 0 { 0. } else { edges[i] };
            let next = (i + 1) % n;
            let b = if next == 0 { 0. } else { edges[next] };
            1. / (3. * n2) + (a + b) / 12.
        })
        .collect();
    let total = 1. + edges.iter().sum::<f64>() + diagonals.iter().sum::<f64>();
    edges.iter_mut().for_each(|w| *w /= total);
    diagonals.iter_mut().for_each(|w| *w /= total);
    (edges, diagonals, 1. / total)
}

fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn normalize(p: Point) -> Point {
    let length = p.iter().map(|x| x * x).sum::<f64>().sqrt();
    if length == 0. {
        [0.; 3]
    } else {
        mul(p, 1. / length)
    }
}

pub(super) fn evaluate(cage: &Cage, topo: &Topology) -> Result<Vec<[LimitFrame; 4]>, GenError> {
    let mut result = vec![[LimitFrame::default(); 4]; cage.faces.len()];
    for (v, &p) in cage.positions.iter().enumerate() {
        if topo.vertex_faces[v].is_empty() {
            continue;
        }
        let ordered = topo.ring(cage, v)?;
        let boundary = topo.vertex_edges[v]
            .iter()
            .any(|&e| topo.edges[e].faces.len() == 1);
        let mut neighbors = Vec::new();
        let mut diagonals = Vec::new();
        let mut sharp = Vec::new();
        for &(fi, ki) in &ordered {
            let face = &cage.faces[fi];
            let next = face[(ki + 1) % 4];
            neighbors.push(sub(cage.positions[next], p));
            diagonals.push(sub(cage.positions[face[(ki + 2) % 4]], p));
            sharp.push(*cage.edges.get(&key(v, next)).unwrap_or(&0.));
        }
        if boundary {
            let &(fi, ki) = ordered
                .last()
                .ok_or_else(|| invalid("empty limit boundary fan"))?;
            let prev = cage.faces[fi][(ki + 3) % 4];
            neighbors.push(sub(cage.positions[prev], p));
            sharp.push(f64::INFINITY);
            sharp[0] = f64::INFINITY;
        }
        let mut ring = Ring {
            center: p,
            neighbors,
            diagonals,
            sharp,
            corner: cage.corners[v],
            boundary,
        };
        let remaining = ring
            .sharp
            .iter()
            .copied()
            .chain([ring.corner])
            .filter(|s| s.is_finite())
            .fold(0., f64::max)
            .ceil() as usize;
        for _ in 0..remaining {
            ring.step();
        }
        let position = ring.position().map(|x| x as f32);
        for _ in 0..24 {
            ring.step();
        }
        let directions = ring.tangent_frames();
        for (i, &(fi, ki)) in ordered.iter().enumerate() {
            let (u, normal) = directions[i];
            let tangent_v = normalize(cross(normal, u));
            result[fi][ki] = LimitFrame {
                position,
                tangent_u: u.map(|x| x as f32),
                tangent_v: tangent_v.map(|x| x as f32),
                normal: normal.map(|x| x as f32),
            };
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dart_weights_match_the_valence_three_known_answer() {
        let (e, d, center) = dart_weights(3);
        assert!((center - 81. / 200.).abs() < 1e-14);
        for (actual, expected) in e.iter().zip([1. / 5., 3. / 20., 3. / 20.]) {
            assert!((actual - expected).abs() < 1e-14);
        }
        for (actual, expected) in d.iter().zip([11. / 400., 1. / 25., 11. / 400.]) {
            assert!((actual - expected).abs() < 1e-14);
        }
    }

    #[test]
    fn dart_mask_is_stationary_for_valences_two_through_twenty() {
        for n in 2..=20 {
            for sharp in 0..n {
                let mut ring = Ring {
                    center: [0.7, -0.4, 1.3],
                    neighbors: (0..n)
                        .map(|i| [i as f64 * 0.7, (i * i) as f64 * 0.11, (i % 3) as f64])
                        .collect(),
                    diagonals: (0..n)
                        .map(|i| [i as f64 * 0.3, (i % 5) as f64 * 0.21, (i * i) as f64 * 0.07])
                        .collect(),
                    sharp: vec![0.; n],
                    corner: 0.,
                    boundary: false,
                };
                ring.sharp[sharp] = f64::INFINITY;
                let before = ring.position();
                ring.step();
                let after = ring.position();
                for (a, b) in before.into_iter().zip(after) {
                    assert!((a - b).abs() < 1e-12, "n={n} sharp={sharp}: {a} {b}");
                }
            }
        }
    }
}
