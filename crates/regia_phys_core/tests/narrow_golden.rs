// SPDX-License-Identifier: MPL-2.0
//! Strict golden for the narrowphase (ADR-14217): 200 generated convex pairs, each collided once by a
//! fresh [`ContactSim`], fold their manifolds (point count, normal, anchors, separations, feature ids)
//! into one word. The word is locked: every supported target (x86-64, aarch64, any OS) must print
//! the same line. A change that moves it changes contact output and needs its own ADR.

use regia_phys_core::contact::sim::{ContactBody, ContactShape, ContactSim, needs_flip};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::narrow::hull::{Capsule, Hull, Sphere};
use regia_phys_core::narrow::vec_math::{Quaternion, Transform, Vec3, normalize, normalize_quat};
use regia_phys_core::{Material, Shape};

/// Seed of the golden mix: `RGNARGLD` read little-endian.
const TAG: u64 = u64::from_le_bytes(*b"RGNARGLD");

/// Locked: the manifold word, touching pairs and total points over the 200 pairs.
const GOLDEN: (u64, usize, usize) = (0x1cd5_b758_3d6e_feef, 87, 132);

/// Xorshift32: integer only, so the inputs are the same bits everywhere.
struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    /// A value in `[lo, hi)` from 24 random bits: exact products and one rounding.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * ((self.next() >> 8) as f32 / 16_777_216.0)
    }

    fn vec(&mut self, h: f32) -> Vec3 {
        Vec3::new(self.range(-h, h), self.range(-h, h), self.range(-h, h))
    }

    fn rotation(&mut self) -> Quaternion {
        normalize_quat(Quaternion::new(
            Vec3::new(
                self.range(-1.0, 1.0),
                self.range(-1.0, 1.0),
                self.range(-1.0, 1.0),
            ),
            self.range(0.1, 1.0),
        ))
    }
}

fn octahedron(s: f32) -> Hull {
    let points = [
        Vec3::new(s, 0.0, 0.0),
        Vec3::new(-s, 0.0, 0.0),
        Vec3::new(0.0, s, 0.0),
        Vec3::new(0.0, -s, 0.0),
        Vec3::new(0.0, 0.0, s),
        Vec3::new(0.0, 0.0, -s),
    ];
    let mut triangles = Vec::new();
    for (x, sx) in [(0u32, 1i32), (1, -1)] {
        for (y, sy) in [(2u32, 1i32), (3, -1)] {
            for (z, sz) in [(4u32, 1i32), (5, -1)] {
                // Counter-clockwise seen from outside: swap two corners in odd octants.
                triangles.push(if sx * sy * sz > 0 { [x, y, z] } else { [x, z, y] });
            }
        }
    }
    Hull::from_triangles(&points, &triangles).expect("octahedron is a closed convex hull")
}

/// A shape of kind `k` (0 sphere, 1 capsule, 2 box, 3 octahedron) and its bounding radius.
fn shape(rng: &mut Rng, k: u32) -> (Shape, f32) {
    match k {
        0 => {
            let r = rng.range(0.1, 0.6);
            (
                Shape::Sphere(Sphere {
                    center: Vec3::ZERO,
                    radius: r,
                }),
                r,
            )
        }
        1 => {
            let h = rng.range(0.1, 0.5);
            let r = rng.range(0.05, 0.3);
            let c = Capsule {
                center1: Vec3::new(-h, 0.0, 0.0),
                center2: Vec3::new(h, 0.0, 0.0),
                radius: r,
            };
            (Shape::Capsule(c), h + r)
        }
        2 => {
            let (x, y, z) = (rng.range(0.1, 0.6), rng.range(0.1, 0.6), rng.range(0.1, 0.6));
            (Shape::Hull(Hull::make_box(x, y, z)), x + y + z)
        }
        _ => {
            let s = rng.range(0.2, 0.7);
            (Shape::Hull(octahedron(s)), s)
        }
    }
}

fn body(p: Vec3, q: Quaternion) -> ContactBody {
    ContactBody {
        transform: Transform { p, q },
        center: p,
        local_center: Vec3::ZERO,
        max_extent: Vec3::new(1.0, 1.0, 1.0),
        is_static: false,
        is_fast: false,
    }
}

fn side(shape: &Shape) -> ContactShape<'_> {
    ContactShape {
        shape,
        material: Material::default(),
        enable_hit_events: false,
    }
}

/// Collides the 200 pairs and returns the golden triple.
fn golden() -> (u64, usize, usize) {
    let mut rng = Rng(0x9e37_79b9);
    let mut mix = Mix::new(TAG);
    let (mut touching, mut points) = (0, 0);
    for i in 0..200u32 {
        let (mut sa, mut ra) = shape(&mut rng, i % 4);
        let (mut sb, mut rb) = shape(&mut rng, (i / 4) % 4);
        if needs_flip(&sa, &sb) {
            core::mem::swap(&mut sa, &mut sb);
            core::mem::swap(&mut ra, &mut rb);
        }
        let qa = rng.rotation();
        let qb = rng.rotation();
        // Centers from deep overlap to just past the bounding spheres.
        let dir = normalize(rng.vec(1.0));
        let pa = rng.vec(2.0);
        let pb = pa + ((ra + rb) * rng.range(0.3, 1.1)) * dir;
        let (ba, bb) = (body(pa, qa), body(pb, qb));

        let mut contact = ContactSim::new(true, false);
        let hit = contact.update(side(&sa), &ba, side(&sb), &bb);
        mix.u64(u64::from(i));
        mix.u64(u64::from(hit));
        contact.manifolds().hash_into(&mut mix);
        if hit {
            touching += 1;
            points += contact.manifold.point_count;
        }
        for p in contact.manifold.points() {
            assert!(
                p.separation.is_finite() && p.anchor_a.x.is_finite(),
                "pair {i}: {p:?}"
            );
        }
    }
    (mix.finish(), touching, points)
}

#[test]
fn narrowphase_golden_is_locked() {
    let got = golden();
    println!(
        "PLATFORM LEGS: narrowphase_golden_is_locked {:#018x} touching {} points {}",
        got.0, got.1, got.2
    );
    assert_eq!(got, GOLDEN, "narrowphase golden moved");
}

#[test]
fn narrowphase_golden_repeats() {
    assert_eq!(golden(), golden());
}
