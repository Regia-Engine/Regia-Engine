// SPDX-License-Identifier: MPL-2.0
//! The world queries against brute force (ADR-14235, spec 142 § 3.9): 10k proxies of mixed kinds and
//! filters, 10k queries of each kind, the same hits in the same order as a loop over every proxy. And
//! the tie rule: at equal fraction or distance the lower id wins, whatever the insertion order and
//! whichever tree each proxy sits in.
//!
//! The shapes here (spheres and boxes, with box-swept casts) stand in for the narrow phase; every
//! shape lies strictly inside its fat box, as in the world.

use core::cmp::Ordering;

use regia_phys_core::DetMath;
use regia_phys_core::PinnedLibm;
use regia_phys_core::float::{det_clamp, det_cmp, det_max, det_min};
use regia_phys_core::linalg::{Aabb, Vec3};
use regia_phys_core::pairs::{BroadPhasePairs, PairFilter, ProxyKind};
use regia_phys_core::query::world::{
    self, Capsule, CastHit, ClosestHit, MoverHit, MoverPlane, QueryFilter, QueryShape, ShapeCastInput,
    ShapeHit, ShapeLookup,
};

#[derive(Clone, Copy, Debug)]
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }

    fn unit(&mut self) -> f32 {
        (self.next() >> 8) as f32 / (1u32 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    fn one_in(&mut self, n: u32) -> bool {
        (self.next() >> 8).is_multiple_of(n)
    }

    fn vec(&mut self, lo: f32, hi: f32) -> Vec3 {
        Vec3::new(self.range(lo, hi), self.range(lo, hi), self.range(lo, hi))
    }
}

fn sqrt_f(x: f32) -> f32 {
    PinnedLibm.sqrt(x)
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    Sphere { center: Vec3, radius: f32 },
    Box { center: Vec3, half: Vec3 },
}

impl Shape {
    fn tight(self) -> Aabb {
        match self {
            Shape::Sphere { center, radius } => Aabb {
                lower: center,
                upper: center,
            }
            .inflate(radius),
            Shape::Box { center, half } => Aabb {
                lower: center - half,
                upper: center + half,
            },
        }
    }

    fn closest(self, p: Vec3) -> (Vec3, f32) {
        match self {
            Shape::Sphere { center, radius } => {
                let d = p - center;
                let len = sqrt_f(d.length_squared());
                if len <= radius {
                    return (p, 0.0);
                }
                (center + (radius / len) * d, len - radius)
            }
            Shape::Box { center, half } => {
                let lo = center - half;
                let hi = center + half;
                let q = Vec3::new(
                    det_clamp(p.x, lo.x, hi.x),
                    det_clamp(p.y, lo.y, hi.y),
                    det_clamp(p.z, lo.z, hi.z),
                );
                (q, sqrt_f((p - q).length_squared()))
            }
        }
    }
}

/// Entry fraction of the segment `o + t d`, `t` in `[0, max]`, into `b`; `None` when it misses or starts
/// inside (`inside_hits` reports a start inside as fraction 0).
fn slab(o: Vec3, d: Vec3, b: Aabb, max: f32, inside_hits: bool) -> Option<f32> {
    let (mut t0, mut t1) = (f32::NEG_INFINITY, f32::INFINITY);
    for (o, d, lo, hi) in [
        (o.x, d.x, b.lower.x, b.upper.x),
        (o.y, d.y, b.lower.y, b.upper.y),
        (o.z, d.z, b.lower.z, b.upper.z),
    ] {
        if d == 0.0 {
            if o < lo || o > hi {
                return None;
            }
            continue;
        }
        let (a, c) = ((lo - o) / d, (hi - o) / d);
        t0 = det_max(t0, det_min(a, c));
        t1 = det_min(t1, det_max(a, c));
    }
    if t0 > t1 || t1 < 0.0 || t0 > max {
        return None;
    }
    if t0 <= 0.0 {
        return inside_hits.then_some(0.0);
    }
    Some(t0)
}

/// The test world's shapes by proxy id.
struct Shapes(Vec<Option<Shape>>);

impl Shapes {
    fn get(&self, id: u32) -> Option<Shape> {
        self.0.get(id as usize).copied().flatten()
    }
}

impl ShapeLookup for Shapes {
    fn ray_cast(&self, id: u32, origin: Vec3, translation: Vec3, max_fraction: f32) -> Option<ShapeHit> {
        let fraction = match self.get(id)? {
            Shape::Sphere { center, radius } => {
                let m = origin - center;
                let c = m.length_squared() - radius * radius;
                if c <= 0.0 {
                    return None;
                }
                let a = translation.length_squared();
                let b = m.dot(translation);
                let disc = b * b - a * c;
                if a == 0.0 || disc < 0.0 || b >= 0.0 {
                    return None;
                }
                let t = (-b - sqrt_f(disc)) / a;
                if t < 0.0 || t > max_fraction {
                    return None;
                }
                t
            }
            Shape::Box { center, half } => {
                let b = Aabb {
                    lower: center - half,
                    upper: center + half,
                };
                slab(origin, translation, b, max_fraction, false)?
            }
        };
        let point = origin + fraction * translation;
        Some(ShapeHit {
            fraction,
            point,
            normal: Vec3::ZERO,
        })
    }

    /// The query shape's box swept against the target's tight box.
    fn shape_cast(&self, id: u32, input: &ShapeCastInput<'_>) -> Option<ShapeHit> {
        let target = self.get(id)?.tight();
        let q = input.shape.aabb()?;
        let c = 0.5 * (q.lower + q.upper);
        let grown = Aabb {
            lower: target.lower - (c - q.lower),
            upper: target.upper + (q.upper - c),
        };
        let fraction = slab(c, input.translation, grown, input.max_fraction, true)?;
        Some(ShapeHit {
            fraction,
            point: c + fraction * input.translation,
            normal: Vec3::ZERO,
        })
    }

    fn overlap(&self, id: u32, shape: &QueryShape<'_>) -> bool {
        let (Some(target), Some(q)) = (self.get(id), shape.aabb()) else {
            return false;
        };
        match target {
            Shape::Sphere { center, radius } => {
                let p = Vec3::new(
                    det_clamp(center.x, q.lower.x, q.upper.x),
                    det_clamp(center.y, q.lower.y, q.upper.y),
                    det_clamp(center.z, q.lower.z, q.upper.z),
                );
                (p - center).length_squared() <= radius * radius
            }
            Shape::Box { .. } => target.tight().overlaps(q),
        }
    }

    fn closest_point(&self, id: u32, point: Vec3) -> Option<(Vec3, f32)> {
        Some(self.get(id)?.closest(point))
    }

    fn collide_mover(&self, id: u32, mover: &Capsule, out: &mut Vec<MoverPlane>) {
        let Some(shape) = self.get(id) else { return };
        for c in [mover.center1, mover.center2] {
            let (p, distance) = shape.closest(c);
            if distance < mover.radius {
                let normal = if distance > 0.0 {
                    (1.0 / distance) * (c - p)
                } else {
                    Vec3::new(0.0, 0.0, 1.0)
                };
                out.push(MoverPlane {
                    normal,
                    offset: normal.dot(p),
                    point: p,
                });
            }
        }
    }
}

struct World {
    bp: BroadPhasePairs,
    shapes: Shapes,
}

const WORLD: f32 = 50.0;

fn random_shape(rng: &mut Lcg, center: Vec3) -> Shape {
    if rng.one_in(2) {
        Shape::Sphere {
            center,
            radius: rng.range(0.2, 1.2),
        }
    } else {
        Shape::Box {
            center,
            half: rng.vec(0.1, 1.0),
        }
    }
}

fn fat_of(shape: Shape, rng: &mut Lcg) -> Aabb {
    // A margin of at least 0.01 keeps every shape strictly inside its fat box.
    shape.tight().inflate(rng.range(0.01, 0.1))
}

/// 10k proxies with holes, mixed kinds and filters, then 50 steps of moves so the trees are refit and
/// rebuilt before the queries run.
fn build_world(seed: u32) -> World {
    let mut rng = Lcg(seed);
    let mut bp = BroadPhasePairs::new();
    let mut shapes = Vec::new();
    let mut id = 0u32;
    while bp.proxy_count() < 10_000 {
        if rng.one_in(20) {
            // A hole in the id range.
            shapes.push(None);
            id += 1;
            continue;
        }
        let center = rng.vec(-WORLD, WORLD);
        let shape = random_shape(&mut rng, center);
        let kind = match (rng.next() >> 8) % 6 {
            0 | 1 => ProxyKind::Static,
            2 => ProxyKind::Kinematic,
            _ => ProxyKind::Dynamic,
        };
        let filter = PairFilter {
            category_bits: 1u64 << ((rng.next() >> 8) % 4),
            mask_bits: if rng.one_in(5) {
                !(1u64 << ((rng.next() >> 8) % 4))
            } else {
                u64::MAX
            },
            group_index: 0,
        };
        let fat = fat_of(shape, &mut rng);
        assert_eq!(bp.create_proxy(id, fat, kind, filter, id), Ok(()));
        shapes.push(Some(shape));
        id += 1;
    }
    let mut events = Vec::new();
    bp.update_pairs(&mut events);
    for _ in 0..50 {
        for (i, slot) in shapes.iter_mut().enumerate() {
            let Some(shape) = slot else { continue };
            let id = i as u32;
            if bp.kind(id) == Some(ProxyKind::Static) || !rng.one_in(4) {
                continue;
            }
            let moved = match *shape {
                Shape::Sphere { center, radius } => Shape::Sphere {
                    center: center + rng.vec(-0.5, 0.5),
                    radius,
                },
                Shape::Box { center, half } => Shape::Box {
                    center: center + rng.vec(-0.5, 0.5),
                    half,
                },
            };
            *shape = moved;
            let tight = moved.tight();
            let fat = bp.fat_aabb(id).expect("live proxy");
            if !fat.contains(tight) {
                assert_eq!(bp.move_proxy(id, fat_of(moved, &mut rng)), Ok(()));
            }
        }
        events.clear();
        bp.update_pairs(&mut events);
        events.clear();
        bp.end_disjoint_pairs(&mut events);
    }
    World {
        bp,
        shapes: Shapes(shapes),
    }
}

fn random_filter(rng: &mut Lcg) -> QueryFilter {
    if rng.one_in(3) {
        QueryFilter {
            category_bits: 1u64 << ((rng.next() >> 8) % 4),
            mask_bits: (rng.next() >> 8) as u64 & 0xf,
            ..QueryFilter::DEFAULT
        }
    } else {
        QueryFilter::DEFAULT
    }
}

/// The ids a brute-force loop considers, ascending.
fn candidates(w: &World, filter: QueryFilter, static_only: bool) -> Vec<u32> {
    (0..w.shapes.0.len() as u32)
        .filter(|&id| match (w.bp.filter(id), w.bp.kind(id)) {
            (Some(f), Some(kind)) => filter.accepts(f) && (!static_only || kind == ProxyKind::Static),
            _ => false,
        })
        .collect()
}

fn by_fraction_then_id(a: &CastHit, b: &CastHit) -> Ordering {
    det_cmp(a.fraction, b.fraction).then(a.id.cmp(&b.id))
}

fn query_points(rng: &mut Lcg, n: usize) -> Vec<Vec3> {
    (0..n).map(|_| rng.vec(-WORLD, WORLD)).collect()
}

const QUERIES: usize = 10_000;

#[test]
fn overlaps_match_brute_force() {
    let w = build_world(0x0b0e_0001);
    let mut rng = Lcg(0x0b0e_0002);
    let mut got = Vec::new();
    let mut total = 0usize;
    for q in 0..QUERIES {
        let static_only = q % 4 == 3;
        let filter = random_filter(&mut rng);
        let c = rng.vec(-WORLD, WORLD);
        let e = rng.vec(0.2, 4.0);
        let aabb = Aabb {
            lower: c - e,
            upper: c + e,
        };
        got.clear();
        if static_only {
            world::overlap_aabb_static(&w.bp, aabb, filter, &mut got);
        } else {
            world::overlap_aabb(&w.bp, aabb, filter, &mut got);
        }
        let want: Vec<u32> = candidates(&w, filter, static_only)
            .into_iter()
            .filter(|&id| w.bp.fat_aabb(id).is_some_and(|f| f.overlaps(aabb)))
            .collect();
        assert_eq!(got, want, "overlap_aabb query {q}");
        total += want.len();

        let points = [c, c + e, c - e, c + Vec3::new(e.x, -e.y, 0.0)];
        let shape = if q % 2 == 0 {
            QueryShape {
                points: &points[..1],
                radius: rng.range(0.2, 3.0),
            }
        } else {
            QueryShape {
                points: &points,
                radius: rng.range(0.0, 0.5),
            }
        };
        got.clear();
        if static_only {
            world::overlap_shape_static(&w.bp, &w.shapes, &shape, filter, &mut got);
        } else {
            world::overlap_shape(&w.bp, &w.shapes, &shape, filter, &mut got);
        }
        let want: Vec<u32> = candidates(&w, filter, static_only)
            .into_iter()
            .filter(|&id| w.shapes.overlap(id, &shape))
            .collect();
        assert_eq!(got, want, "overlap_shape query {q}");
        total += want.len();
    }
    assert!(total > QUERIES, "queries too sparse: {total} hits");
}

#[test]
fn ray_casts_match_brute_force() {
    let w = build_world(0x0b0e_0011);
    let mut rng = Lcg(0x0b0e_0012);
    let mut got = Vec::new();
    let mut total = 0usize;
    for q in 0..QUERIES {
        let static_only = q % 4 == 3;
        let filter = random_filter(&mut rng);
        let origin = rng.vec(-WORLD, WORLD);
        let translation = if q % 10 == 0 {
            Vec3::new(rng.range(-40.0, 40.0), 0.0, 0.0)
        } else {
            rng.vec(-40.0, 40.0)
        };
        let mut want: Vec<CastHit> = candidates(&w, filter, static_only)
            .into_iter()
            .filter_map(|id| {
                w.shapes.ray_cast(id, origin, translation, 1.0).map(|h| CastHit {
                    id,
                    fraction: h.fraction,
                    point: h.point,
                    normal: h.normal,
                })
            })
            .collect();
        want.sort_by(by_fraction_then_id);
        got.clear();
        if static_only {
            world::cast_ray_static(&w.bp, &w.shapes, origin, translation, filter, &mut got);
        } else {
            world::cast_ray(&w.bp, &w.shapes, origin, translation, filter, &mut got);
            let closest = world::cast_ray_closest(&w.bp, &w.shapes, origin, translation, filter);
            assert_eq!(closest, want.first().copied(), "cast_ray_closest query {q}");
        }
        assert_eq!(got, want, "cast_ray query {q}");
        total += want.len();
    }
    assert!(total > QUERIES / 5, "rays too sparse: {total} hits");
}

#[test]
fn shape_casts_match_brute_force() {
    let w = build_world(0x0b0e_0021);
    let mut rng = Lcg(0x0b0e_0022);
    let mut got = Vec::new();
    let mut total = 0usize;
    for q in 0..QUERIES {
        let static_only = q % 4 == 3;
        let filter = random_filter(&mut rng);
        let c = rng.vec(-WORLD, WORLD);
        let points = [c, c + rng.vec(-1.0, 1.0)];
        let shape = QueryShape {
            points: &points[..1 + q % 2],
            radius: rng.range(0.0, 1.0),
        };
        let translation = rng.vec(-20.0, 20.0);
        let input = ShapeCastInput {
            shape,
            translation,
            max_fraction: 1.0,
            can_encroach: false,
        };
        let mut want: Vec<CastHit> = candidates(&w, filter, static_only)
            .into_iter()
            .filter_map(|id| {
                w.shapes.shape_cast(id, &input).map(|h| CastHit {
                    id,
                    fraction: h.fraction,
                    point: h.point,
                    normal: h.normal,
                })
            })
            .collect();
        want.sort_by(by_fraction_then_id);
        got.clear();
        if static_only {
            world::cast_shape_static(&w.bp, &w.shapes, &shape, translation, filter, &mut got);
        } else {
            world::cast_shape(&w.bp, &w.shapes, &shape, translation, filter, &mut got);
            let closest = world::cast_shape_closest(&w.bp, &w.shapes, &shape, translation, filter);
            assert_eq!(closest, want.first().copied(), "cast_shape_closest query {q}");
        }
        assert_eq!(got, want, "cast_shape query {q}");
        total += want.len();
    }
    assert!(total > QUERIES, "shape casts too sparse: {total} hits");
}

#[test]
fn mover_queries_match_brute_force() {
    let w = build_world(0x0b0e_0031);
    let mut rng = Lcg(0x0b0e_0032);
    let mut got = Vec::new();
    let (mut blocked, mut touching) = (0usize, 0usize);
    for q in 0..QUERIES {
        let filter = random_filter(&mut rng);
        let c = rng.vec(-WORLD, WORLD);
        let mover = Capsule {
            center1: c,
            center2: c + Vec3::new(0.0, 0.0, rng.range(0.0, 1.5)),
            radius: rng.range(0.1, 1.0),
        };
        let translation = rng.vec(-10.0, 10.0);
        // Veto every seventh id, as a character ignoring its own shapes would.
        let accept = |id: u32| id % 7 != 3;

        let centers = [mover.center1, mover.center2];
        let input = ShapeCastInput {
            shape: QueryShape {
                points: &centers,
                radius: mover.radius,
            },
            translation,
            max_fraction: 1.0,
            can_encroach: mover.radius > 0.0,
        };
        let mut want_fraction = 1.0f32;
        for id in candidates(&w, filter, false) {
            if !accept(id) {
                continue;
            }
            if let Some(h) = w.shapes.shape_cast(id, &input)
                && h.fraction > 0.0
            {
                want_fraction = det_min(want_fraction, h.fraction);
            }
        }
        let fraction = world::cast_mover(&w.bp, &w.shapes, &mover, translation, filter, accept);
        assert_eq!(
            fraction.to_bits(),
            want_fraction.to_bits(),
            "cast_mover query {q}"
        );
        blocked += usize::from(fraction < 1.0);

        let mut want: Vec<MoverHit> = Vec::new();
        let mut planes = Vec::new();
        for id in candidates(&w, filter, false) {
            planes.clear();
            w.shapes.collide_mover(id, &mover, &mut planes);
            want.extend(planes.iter().map(|&plane| MoverHit { id, plane }));
        }
        got.clear();
        world::collide_mover(&w.bp, &w.shapes, &mover, filter, &mut got);
        assert_eq!(got, want, "collide_mover query {q}");
        touching += want.len();
    }
    assert!(
        blocked > QUERIES / 20 && touching > QUERIES / 20,
        "mover queries too sparse: {blocked} blocked, {touching} planes"
    );
}

#[test]
fn closest_point_matches_brute_force() {
    let w = build_world(0x0b0e_0041);
    let mut rng = Lcg(0x0b0e_0042);
    let mut found = 0usize;
    for (q, point) in query_points(&mut Lcg(0x0b0e_0043), QUERIES)
        .into_iter()
        .enumerate()
    {
        let filter = random_filter(&mut rng);
        let radius = rng.range(0.0, 4.0);
        let mut want: Option<ClosestHit> = None;
        for id in candidates(&w, filter, false) {
            let (p, distance) = w.shapes.closest(id, point);
            if distance <= radius && want.is_none_or(|b| distance < b.distance) {
                want = Some(ClosestHit {
                    id,
                    point: p,
                    distance,
                });
            }
        }
        let got = world::closest_point(&w.bp, &w.shapes, point, radius, filter);
        assert_eq!(got, want, "closest_point query {q}");
        found += usize::from(got.is_some());
    }
    assert!(found > QUERIES / 10, "closest-point queries too sparse: {found}");
}

impl Shapes {
    fn closest(&self, id: u32, point: Vec3) -> (Vec3, f32) {
        self.get(id).map_or((point, f32::INFINITY), |s| s.closest(point))
    }
}

/// Two identical boxes with ids 3 and 7 among distractors, inserted in both orders and in every
/// combination of trees: every closest query must return id 3, and every all-hits query must list 3
/// before 7.
#[test]
fn ties_go_to_the_lower_id() {
    let twin = Shape::Box {
        center: Vec3::new(10.0, 0.5, 0.5),
        half: Vec3::new(1.0, 1.0, 1.0),
    };
    let kinds = [ProxyKind::Static, ProxyKind::Kinematic, ProxyKind::Dynamic];
    for kind3 in kinds {
        for kind7 in kinds {
            for reversed in [false, true] {
                let mut rng = Lcg(0x71e5);
                let mut shapes = vec![None; 64];
                let mut order: Vec<u32> = (0..64).collect();
                if reversed {
                    order.reverse();
                }
                for id in 0..64u32 {
                    if id == 3 || id == 7 {
                        shapes[id as usize] = Some(twin);
                    } else {
                        // Distractors away from the ray and the query point.
                        let c = Vec3::new(
                            rng.range(-20.0, 20.0),
                            rng.range(5.0, 20.0),
                            rng.range(-20.0, 20.0),
                        );
                        shapes[id as usize] = Some(random_shape(&mut rng, c));
                    }
                }
                let mut bp = BroadPhasePairs::new();
                for &id in &order {
                    let kind = match id {
                        3 => kind3,
                        7 => kind7,
                        _ => kinds[id as usize % 3],
                    };
                    let shape = shapes[id as usize].expect("set above");
                    let fat = shape.tight().inflate(0.05);
                    assert_eq!(bp.create_proxy(id, fat, kind, PairFilter::DEFAULT, id), Ok(()));
                }
                let mut events = Vec::new();
                bp.update_pairs(&mut events);
                let shapes = Shapes(shapes);
                let filter = QueryFilter::DEFAULT;
                let case = format!("kinds {kind3:?}/{kind7:?}, reversed {reversed}");

                let origin = Vec3::new(0.0, 0.5, 0.5);
                let translation = Vec3::new(20.0, 0.0, 0.0);
                let hit = world::cast_ray_closest(&bp, &shapes, origin, translation, filter)
                    .expect("ray hits the twins");
                assert_eq!(hit.id, 3, "ray closest, {case}");
                let mut all = Vec::new();
                world::cast_ray(&bp, &shapes, origin, translation, filter, &mut all);
                let ids: Vec<u32> = all.iter().map(|h| h.id).collect();
                assert_eq!(ids, [3, 7], "ray all, {case}");

                let points = [origin];
                let probe = QueryShape {
                    points: &points,
                    radius: 0.25,
                };
                let hit = world::cast_shape_closest(&bp, &shapes, &probe, translation, filter)
                    .expect("cast hits the twins");
                assert_eq!(hit.id, 3, "shape closest, {case}");

                let near = world::closest_point(&bp, &shapes, Vec3::new(7.0, 0.5, 0.5), 3.0, filter)
                    .expect("twins within the radius");
                assert_eq!(near.id, 3, "closest point, {case}");

                // A ray starting inside both twins: every hit is at fraction 0 for the shape casts, and
                // fraction 0 must not end the walk before the lower id is seen.
                let inside = [Vec3::new(10.0, 0.5, 0.5)];
                let probe = QueryShape {
                    points: &inside,
                    radius: 0.1,
                };
                let hit = world::cast_shape_closest(&bp, &shapes, &probe, translation, filter)
                    .expect("starts inside");
                assert_eq!((hit.id, hit.fraction), (3, 0.0), "zero-fraction closest, {case}");
            }
        }
    }
}
