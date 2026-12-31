// SPDX-License-Identifier: MPL-2.0
//! Service 3: hull pair tests through `regia_phys_core::narrow::convex::collide_hulls`.
//!
//! Geometry is immutable and shared: a few hull prototypes of 14 vertices and 18 faces (the
//! measured records average about 94 vertices over 6.5 parts, so about 14 per part). Each pair
//! owns its relative transform, its `SatCache` and its manifold, so pair tests are independent;
//! the manifolds come back by pair index and the digest folds them in pair order, which is where
//! a solver's ordered response pass would read them.

use regia_phys_core::linalg::{Quaternion, Transform, Vec3};
use regia_phys_core::narrow::convex::collide_hulls;
use regia_phys_core::narrow::manifold::SatCache;
use regia_phys_core::narrow::{Hull, LocalManifold};

use crate::{Digest, Exec, Kernel, Rng, Shape, ordered_map};

/// Hull prototypes shared by every pair.
const PROTOTYPES: usize = 8;

/// The six ring directions at 60 degree steps on XZ.
const RING: [(f32, f32); 6] = [
    (1.0, 0.0),
    (0.5, 0.866_025_4),
    (-0.5, 0.866_025_4),
    (-1.0, 0.0),
    (-0.5, -0.866_025_4),
    (0.5, -0.866_025_4),
];

/// A closed convex hull: two poles, two rings of six, outward counter-clockwise triangles.
fn prototype(a: f32, b: f32, c: f32) -> Result<Hull, String> {
    let h = 0.5 * b;
    let mut points = vec![Vec3::new(0.0, b, 0.0), Vec3::new(0.0, -b, 0.0)];
    for y in [h, -h] {
        for (x, z) in RING {
            points.push(Vec3::new(x * a, y, z * c));
        }
    }
    let top = |j: usize| (2 + j % 6) as u32;
    let bottom = |j: usize| (8 + j % 6) as u32;
    let mut triangles = Vec::with_capacity(24);
    for j in 0..6 {
        triangles.push([0, top(j + 1), top(j)]);
        triangles.push([1, bottom(j), bottom(j + 1)]);
        triangles.push([top(j), top(j + 1), bottom(j + 1)]);
        triangles.push([top(j), bottom(j + 1), bottom(j)]);
    }
    Hull::from_triangles(&points, &triangles).map_err(|e| e.to_string())
}

/// A unit quaternion from four random components (no trigonometry, so every host agrees).
fn random_rotation(rng: &mut Rng) -> Quaternion {
    loop {
        let v = Vec3::new(rng.range(-1.0, 1.0), rng.range(-1.0, 1.0), rng.range(-1.0, 1.0));
        let s = rng.range(-1.0, 1.0);
        let n2 = v.x * v.x + v.y * v.y + v.z * v.z + s * s;
        if n2 > 0.01 {
            let inv = 1.0 / n2.sqrt();
            return Quaternion::new(Vec3::new(v.x * inv, v.y * inv, v.z * inv), s * inv);
        }
    }
}

/// One candidate pair and its persistent state.
#[derive(Clone)]
struct Pair {
    a: usize,
    b: usize,
    offset: Vec3,
    rotation: Quaternion,
    cache: SatCache,
    manifold: LocalManifold,
}

/// The collision workload.
pub struct Collision {
    hulls: Vec<Hull>,
    pairs: Vec<Pair>,
    rng: Rng,
}

impl Collision {
    /// `shape.narrow_tests` pairs over eight shared hull prototypes.
    ///
    /// # Errors
    ///
    /// When a prototype hull does not build.
    pub fn new(shape: &Shape, seed: u64) -> Result<Self, String> {
        let mut rng = Rng::new(seed ^ 0x03);
        let mut hulls = Vec::with_capacity(PROTOTYPES);
        for _ in 0..PROTOTYPES {
            hulls.push(prototype(
                rng.range(1.0, 3.0),
                rng.range(1.0, 3.0),
                rng.range(1.0, 3.0),
            )?);
        }
        let reach = |h: &Hull| {
            let e = h.aabb.upper - h.aabb.lower;
            0.5 * e.x.max(e.y).max(e.z)
        };
        let pairs = (0..shape.narrow_tests)
            .map(|_| {
                let a = rng.below(PROTOTYPES);
                let b = rng.below(PROTOTYPES);
                let d = (reach(&hulls[a]) + reach(&hulls[b])) * rng.range(0.6, 1.4);
                let dir = Vec3::new(rng.range(-1.0, 1.0), rng.range(-0.3, 0.3), rng.range(-1.0, 1.0));
                let len = (dir.x * dir.x + dir.y * dir.y + dir.z * dir.z).sqrt().max(1e-3);
                Pair {
                    a,
                    b,
                    offset: Vec3::new(dir.x / len * d, dir.y / len * d, dir.z / len * d),
                    rotation: random_rotation(&mut rng),
                    cache: SatCache::default(),
                    manifold: LocalManifold::default(),
                }
            })
            .collect();
        Ok(Collision { hulls, pairs, rng })
    }
}

impl Kernel for Collision {
    fn items(&self) -> usize {
        self.pairs.len()
    }

    fn step(&mut self, _tick: u32, exec: Exec) -> Result<Digest, String> {
        for p in &mut self.pairs {
            p.offset = Vec3::new(
                p.offset.x + self.rng.range(-0.05, 0.05),
                p.offset.y,
                p.offset.z + self.rng.range(-0.05, 0.05),
            );
        }
        let hulls = &self.hulls;
        let results = ordered_map(&mut self.pairs, exec, |_, p| {
            let xf = Transform::new(p.offset, p.rotation);
            collide_hulls(&mut p.manifold, &hulls[p.a], &hulls[p.b], xf, &mut p.cache);
            let m = &p.manifold;
            let mut d = Digest::default();
            d.push(m.point_count as u64);
            d.push(u64::from(p.cache.kind) | (u64::from(p.cache.hit) << 8));
            if m.point_count > 0 {
                d.push_f32(m.normal.x);
                d.push_f32(m.normal.y);
                d.push_f32(m.normal.z);
            }
            for pt in &m.points[..m.point_count] {
                d.push_f32(pt.separation);
                d.push_f32(pt.point.x);
                d.push_f32(pt.point.y);
                d.push_f32(pt.point.z);
            }
            d.0
        });
        let mut digest = Digest::default();
        for r in results {
            digest.push(r);
        }
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prototype_is_fourteen_vertices() {
        let h = prototype(1.0, 2.0, 1.5).expect("prototype builds");
        assert_eq!(h.vertex_count(), 14);
        assert!(h.face_count() >= 18, "faces {}", h.face_count());
    }
}
