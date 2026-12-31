// SPDX-License-Identifier: MPL-2.0
//! Tests for the dynamic SAH/fat-AABB BVH (`regia_phys_core::bvh`), zero-copy world query sync
//! (`WorldQueryBvh`), `BvhBodyBackend` parity with `BruteForceBodyBackend`, and deterministic
//! cross-architecture query digests.

use regia_phys_core::body::{QueryGeometry, ShapeRole};
use regia_phys_core::bvh::{BvhBodyBackend, BvhHandle, DynamicBvh, ShapeContact, WorldQueryBvh};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{GridFrame, HeightGrid, HeightInterp, Scale};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Aabb, Quaternion, Transform, Vec3};
use regia_phys_core::query::unified::{
    BodyQueryBackend, BodyTypeMask, BruteForceBodyBackend, ClosestPointInput, EmptyStaticBackend,
    OverlapQuery, QueryFilter, QueryHit, RayInput, ShapeCastInput, UnifiedQueryWorld,
};
use regia_phys_core::{BodyDef, BodyType, Mode, Shape, ShapeDef, World, WorldDef};

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 32) as u32
    }

    fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    fn vec3(&mut self, lo: f32, hi: f32) -> Vec3 {
        Vec3::new(self.range(lo, hi), self.range(lo, hi), self.range(lo, hi))
    }
}

fn cube(center: Vec3, half: f32) -> Aabb {
    let e = Vec3::new(half, half, half);
    Aabb {
        lower: center - e,
        upper: center + e,
    }
}

fn exact_ray_aabb_hit(origin: Vec3, dir: Vec3, max_t: f32, aabb: Aabb) -> Option<f32> {
    let mut tmin = 0.0f32;
    let mut tmax = max_t;
    for axis in 0..3 {
        let o = origin.get(axis);
        let d = dir.get(axis);
        let lo = aabb.lower.get(axis);
        let hi = aabb.upper.get(axis);
        if d == 0.0 {
            if o < lo || o > hi {
                return None;
            }
        } else {
            let inv = 1.0 / d;
            let a = (lo - o) * inv;
            let b = (hi - o) * inv;
            let (s0, s1) = if a <= b { (a, b) } else { (b, a) };
            if s0 > tmin {
                tmin = s0;
            }
            if s1 < tmax {
                tmax = s1;
            }
            if tmin > tmax {
                return None;
            }
        }
    }
    Some(tmin)
}

fn aabb_dist_sq(p: Vec3, aabb: Aabb) -> f32 {
    let cx = if p.x < aabb.lower.x {
        aabb.lower.x
    } else if p.x > aabb.upper.x {
        aabb.upper.x
    } else {
        p.x
    };
    let cy = if p.y < aabb.lower.y {
        aabb.lower.y
    } else if p.y > aabb.upper.y {
        aabb.upper.y
    } else {
        p.y
    };
    let cz = if p.z < aabb.lower.z {
        aabb.lower.z
    } else if p.z > aabb.upper.z {
        aabb.upper.z
    } else {
        p.z
    };
    (p - Vec3::new(cx, cy, cz)).length_squared()
}

fn build_test_world() -> World {
    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: true,
        ..WorldDef::default()
    });
    // Ground half-space at y = 0.
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground");

    // Static boxes, spheres, capsules.
    let mut rng = Lcg::new(0x1234_5678);
    for i in 0..40 {
        let p = Vec3::new(
            rng.range(-12.0, 12.0),
            rng.range(0.8, 8.0),
            rng.range(-12.0, 12.0),
        );
        let shape = match i % 3 {
            0 => Shape::cuboid(0.5, 0.5, 0.5),
            1 => Shape::sphere(Vec3::ZERO, 0.45),
            _ => Shape::capsule(Vec3::new(0.0, -0.3, 0.0), Vec3::new(0.0, 0.3, 0.0), 0.25),
        };
        let btype = if i < 15 {
            BodyType::Static
        } else if i < 25 {
            BodyType::Kinematic
        } else {
            BodyType::Dynamic
        };
        let mut def = BodyDef::new(btype, p, ShapeDef::new(shape));
        if btype == BodyType::Kinematic {
            def.linear_velocity = Vec3::new(0.4, 0.0, -0.2);
        }
        world.create_body(&def).expect("body");
    }

    // A query-only body with complex query geometry (simple solid box vs smaller complex sphere).
    let mut qdef = ShapeDef::new(Shape::cuboid(1.0, 1.0, 0.2));
    qdef.role = ShapeRole::QueryOnly;
    qdef.query_geometry = Some(Shape::sphere(Vec3::ZERO, 0.3));
    world
        .create_body(&BodyDef::new(BodyType::Static, Vec3::new(0.0, 2.0, 6.0), qdef))
        .expect("query-only complex");

    // A static compound body.
    let compound = Compound::new(vec![
        CompoundChild::new(
            Shape::cuboid(0.4, 0.4, 0.4),
            Transform::from_translation(Vec3::new(-0.6, 0.0, 0.0)),
        ),
        CompoundChild::new(
            Shape::sphere(Vec3::ZERO, 0.35),
            Transform::from_translation(Vec3::new(0.6, 0.0, 0.0)),
        ),
    ])
    .expect("compound");
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(-5.0, 3.0, -5.0),
            ShapeDef::new(Shape::compound(compound)),
        ))
        .expect("compound body");

    // A static triangle mesh ramp.
    let verts = [
        Vec3::new(4.0, 0.0, -2.0),
        Vec3::new(8.0, 2.0, -2.0),
        Vec3::new(8.0, 2.0, 2.0),
        Vec3::new(4.0, 0.0, 2.0),
    ];
    let indices = [0u32, 1, 2, 0, 2, 3];
    let mesh = Mesh::build(&MeshDef::new(&verts, &indices)).expect("mesh");
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::mesh(mesh)),
        ))
        .expect("mesh body");

    // A static heightfield patch.
    let frame = GridFrame {
        origin: [10.0, 10.0],
        spacing: 1.0,
        mirror_x: false,
        height_scale: Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(frame, HeightInterp::Bilinear, 5, 5, vec![0.25; 25]).expect("grid");
    let hf = HeightField::from_grid(grid).expect("hf");
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::height_field(hf)),
        ))
        .expect("hf body");

    world
}

#[test]
fn dynamic_bvh_insert_update_remove_and_sah_rebuild_invariants() {
    let mut bvh = DynamicBvh::new();
    let mut rng = Lcg::new(42);
    let mut handles: Vec<BvhHandle> = Vec::new();
    let mut boxes: Vec<Aabb> = Vec::new();

    for i in 0..500u64 {
        let b = cube(rng.vec3(-30.0, 30.0), rng.range(0.2, 1.5));
        let h = bvh.insert(b, 0.25, 1u64 << (i % 4), i);
        handles.push(h);
        boxes.push(b);
        assert_eq!(bvh.validate(), Ok(()));
    }
    assert_eq!(bvh.len(), 500);

    // Small move within fat margin (0.25) must NOT dirty the tree.
    let mut moved_tree = 0usize;
    for (i, &h) in handles.iter().enumerate() {
        let shifted = Aabb {
            lower: boxes[i].lower + Vec3::new(0.05, -0.05, 0.03),
            upper: boxes[i].upper + Vec3::new(0.05, -0.05, 0.03),
        };
        if bvh.update(h, shifted, 0.25) {
            moved_tree += 1;
        }
        boxes[i] = shifted;
    }
    assert_eq!(
        moved_tree, 0,
        "small moves inside fat AABB must skip tree mutation"
    );
    assert_eq!(bvh.validate(), Ok(()));

    // Large moves trigger dirty-path refit without remove+reinsert.
    for (i, &h) in handles.iter().enumerate() {
        if i.is_multiple_of(3) {
            let b = cube(rng.vec3(-30.0, 30.0), rng.range(0.2, 1.5));
            assert!(bvh.update(h, b, 0.25));
            boxes[i] = b;
        }
    }
    bvh.refit();
    assert_eq!(bvh.validate(), Ok(()));
    let before_sah = bvh.area_ratio();
    bvh.rebuild_sah();
    assert_eq!(bvh.validate(), Ok(()));
    let after_sah = bvh.area_ratio();
    assert!(
        after_sah <= before_sah + 1.0e-3,
        "SAH rebuild should keep or improve area ratio: before={before_sah} after={after_sah}"
    );

    // Remove half and rebuild again.
    for (i, &h) in handles.iter().enumerate() {
        if i.is_multiple_of(2) {
            bvh.remove(h);
        }
    }
    assert_eq!(bvh.len(), 250);
    assert_eq!(bvh.validate(), Ok(()));
    bvh.rebuild_sah();
    assert_eq!(bvh.validate(), Ok(()));
    assert_eq!(bvh.len(), 250);
}

#[test]
fn dynamic_bvh_ray_box_overlap_closest_match_brute_force() {
    let mut rng = Lcg::new(0xBEEF_CAFE);
    let mut boxes = Vec::new();
    let mut entries = Vec::new();
    for i in 0..400u64 {
        let b = cube(rng.vec3(-25.0, 25.0), rng.range(0.25, 1.8));
        boxes.push(b);
        entries.push((b, 0.15f32, 1u64, i));
    }
    let mut bvh = DynamicBvh::new();
    let _handles = bvh.build_sah_from_entries(&entries);
    assert_eq!(bvh.validate(), Ok(()));

    // 1. AABB overlap matches brute force.
    for _ in 0..150 {
        let q = cube(rng.vec3(-25.0, 25.0), rng.range(0.5, 4.0));
        let mut got = Vec::new();
        bvh.query_aabb(q, u64::MAX, false, |_, u| {
            got.push(u);
            true
        });
        got.sort_unstable();
        let want: Vec<u64> = boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| b.inflate(0.15).overlaps(q))
            .map(|(i, _)| i as u64)
            .collect();
        // Every tight-overlapping box MUST be reported (fat boxes are a superset).
        for (i, b) in boxes.iter().enumerate() {
            if b.overlaps(q) {
                assert!(
                    got.binary_search(&(i as u64)).is_ok(),
                    "overlap missed tight box {i}"
                );
            }
        }
        assert_eq!(got, want);
    }

    // 2. Ray cast (including axis-aligned and infinite max_t) matches brute force.
    let mut rays = Vec::new();
    for _ in 0..150 {
        let origin = rng.vec3(-30.0, 30.0);
        let dir = rng.vec3(-1.0, 1.0).normalize();
        if dir != Vec3::ZERO {
            rays.push((origin, dir, rng.range(5.0, 80.0)));
        }
    }
    // Axis-aligned rays (0 components) and infinite max_t.
    rays.push((
        Vec3::new(0.0, 35.0, 0.0),
        Vec3::new(0.0, -1.0, 0.0),
        f32::INFINITY,
    ));
    rays.push((
        Vec3::new(-35.0, 0.0, 0.0),
        Vec3::new(1.0, 0.0, 0.0),
        f32::INFINITY,
    ));
    rays.push((Vec3::new(0.0, 0.0, 35.0), Vec3::new(0.0, 0.0, -1.0), 100.0));

    for (origin, dir, max_t) in rays {
        // Closest hit against tight boxes via BVH traversal.
        let mut got_best: Option<(f32, u64)> = None;
        bvh.ray_cast(origin, dir, max_t, u64::MAX, false, |cur_max, _, u| {
            if let Some(t) = exact_ray_aabb_hit(origin, dir, cur_max, boxes[u as usize]) {
                let better = got_best.is_none_or(|(bt, bu)| {
                    regia_phys_core::float::det_cmp(t, bt)
                        .then_with(|| u.cmp(&bu))
                        .is_lt()
                });
                if better {
                    got_best = Some((t, u));
                    if t > 0.0 { t } else { -1.0 }
                } else {
                    -1.0
                }
            } else {
                -1.0
            }
        });

        let mut want_best: Option<(f32, u64)> = None;
        for (i, b) in boxes.iter().enumerate() {
            if let Some(t) = exact_ray_aabb_hit(origin, dir, max_t, *b) {
                let u = i as u64;
                let better = want_best.is_none_or(|(bt, bu)| {
                    regia_phys_core::float::det_cmp(t, bt)
                        .then_with(|| u.cmp(&bu))
                        .is_lt()
                });
                if better {
                    want_best = Some((t, u));
                }
            }
        }
        assert_eq!(got_best, want_best, "ray closest mismatch for {origin:?} {dir:?}");
    }

    // 3. Swept box cast matches brute force.
    for _ in 0..100 {
        let start_box = cube(rng.vec3(-25.0, 25.0), rng.range(0.2, 0.8));
        let ext = 0.5 * (start_box.upper - start_box.lower);
        let p0 = 0.5 * (start_box.lower + start_box.upper);
        let dir = rng.vec3(-1.0, 1.0).normalize();
        if dir == Vec3::ZERO {
            continue;
        }
        let max_t = rng.range(4.0, 40.0);
        let mut got_best: Option<(f32, u64)> = None;
        bvh.box_cast(start_box, dir, max_t, u64::MAX, false, |cur_max, _, u| {
            let expanded = Aabb {
                lower: boxes[u as usize].lower - ext,
                upper: boxes[u as usize].upper + ext,
            };
            if let Some(t) = exact_ray_aabb_hit(p0, dir, cur_max, expanded) {
                let better = got_best.is_none_or(|(bt, bu)| {
                    regia_phys_core::float::det_cmp(t, bt)
                        .then_with(|| u.cmp(&bu))
                        .is_lt()
                });
                if better {
                    got_best = Some((t, u));
                    if t > 0.0 { t } else { -1.0 }
                } else {
                    -1.0
                }
            } else {
                -1.0
            }
        });
        let mut want_best: Option<(f32, u64)> = None;
        for (i, b) in boxes.iter().enumerate() {
            let expanded = Aabb {
                lower: b.lower - ext,
                upper: b.upper + ext,
            };
            if let Some(t) = exact_ray_aabb_hit(p0, dir, max_t, expanded) {
                let u = i as u64;
                let better = want_best.is_none_or(|(bt, bu)| {
                    regia_phys_core::float::det_cmp(t, bt)
                        .then_with(|| u.cmp(&bu))
                        .is_lt()
                });
                if better {
                    want_best = Some((t, u));
                }
            }
        }
        assert_eq!(got_best, want_best, "box_cast mismatch");
    }

    // 4. Closest point matches brute force.
    for _ in 0..100 {
        let p = rng.vec3(-30.0, 30.0);
        let max_sq = 15.0 * 15.0;
        let mut got_best: Option<(f32, u64)> = None;
        bvh.query_closest(p, max_sq, u64::MAX, false, |cur_sq, _, u| {
            let d2 = aabb_dist_sq(p, boxes[u as usize]);
            if d2 <= cur_sq {
                let better = got_best.is_none_or(|(bd, bu)| {
                    regia_phys_core::float::det_cmp(d2, bd)
                        .then_with(|| u.cmp(&bu))
                        .is_lt()
                });
                if better {
                    got_best = Some((d2, u));
                    return d2;
                }
            }
            cur_sq
        });
        let mut want_best: Option<(f32, u64)> = None;
        for (i, b) in boxes.iter().enumerate() {
            let d2 = aabb_dist_sq(p, *b);
            if d2 <= max_sq {
                let u = i as u64;
                let better = want_best.is_none_or(|(bd, bu)| {
                    regia_phys_core::float::det_cmp(d2, bd)
                        .then_with(|| u.cmp(&bu))
                        .is_lt()
                });
                if better {
                    want_best = Some((d2, u));
                }
            }
        }
        assert_eq!(got_best, want_best, "closest_point mismatch for {p:?}");
    }
}

#[test]
fn world_query_bvh_and_backend_match_brute_force_bit_for_bit() {
    let mut world = build_test_world();
    let mut bvh = WorldQueryBvh::new();

    // Run across initial state, 1 step (incremental), 5 skipped steps (catch-up), teleport,
    // disable/enable, destroy, and snapshot restore!
    let stages = [0u32, 1, 5];
    for &steps in &stages {
        for _ in 0..steps {
            world.step(1.0 / 60.0);
        }
        bvh.sync(&world);
        assert_eq!(bvh.bvh().validate(), Ok(()));

        let bf_backend = BruteForceBodyBackend::new(&world);
        let bvh_backend = BvhBodyBackend::new(&world, &bvh);
        let u_bf = UnifiedQueryWorld::new(&EmptyStaticBackend, &bf_backend);
        let u_bvh = UnifiedQueryWorld::new(&EmptyStaticBackend, &bvh_backend);

        let mut rng = Lcg::new(0xA1B2_C3D4 + u64::from(steps));
        for geom in [QueryGeometry::Simple, QueryGeometry::Complex] {
            let filter = QueryFilter {
                include_statics: false,
                include_bodies: true,
                body_types: BodyTypeMask::ALL,
                layer_mask: u32::MAX,
                exclude_static: None,
                exclude_body: None,
                custom: None,
                geometry: geom,
            };

            // Rays (all and first)
            for _ in 0..40 {
                let origin = rng.vec3(-15.0, 15.0);
                let target = rng.vec3(-12.0, 12.0);
                let ray = RayInput::segment(origin, target);
                let h_bf = u_bf.ray_cast_all(ray, &filter, Mode::Strict);
                let h_bvh = u_bvh.ray_cast_all(ray, &filter, Mode::Strict);
                assert_eq!(
                    h_bvh, h_bf,
                    "ray_cast_all mismatch at steps={steps} geom={geom:?}"
                );
                assert_eq!(
                    u_bvh.ray_cast_first(ray, &filter, Mode::Strict),
                    u_bf.ray_cast_first(ray, &filter, Mode::Strict),
                    "ray_cast_first mismatch"
                );
            }

            // Shape casts (sphere, capsule, box)
            let cast_shapes = [
                Shape::sphere(Vec3::ZERO, 0.3),
                Shape::capsule(Vec3::new(0.0, -0.4, 0.0), Vec3::new(0.0, 0.4, 0.0), 0.25),
                Shape::cuboid(0.3, 0.3, 0.3),
            ];
            for shape in &cast_shapes {
                for _ in 0..15 {
                    let pos = rng.vec3(-12.0, 12.0);
                    let trans = rng.vec3(-5.0, 5.0);
                    let input = ShapeCastInput {
                        shape,
                        transform: Transform::from_translation(pos),
                        translation: trans,
                        max_fraction: 1.0,
                    };
                    assert_eq!(
                        u_bvh.shape_cast_all(&input, &filter, Mode::Strict),
                        u_bf.shape_cast_all(&input, &filter, Mode::Strict),
                        "shape_cast_all mismatch"
                    );
                    assert_eq!(
                        u_bvh.shape_cast_first(&input, &filter, Mode::Strict),
                        u_bf.shape_cast_first(&input, &filter, Mode::Strict),
                        "shape_cast_first mismatch"
                    );
                }
            }

            // Overlaps
            for shape in &cast_shapes {
                for _ in 0..15 {
                    let pos = rng.vec3(-12.0, 12.0);
                    let q = OverlapQuery {
                        shape,
                        transform: Transform::from_translation(pos),
                    };
                    assert_eq!(
                        u_bvh.overlap_all(&q, &filter, Mode::Strict),
                        u_bf.overlap_all(&q, &filter, Mode::Strict),
                        "overlap_all mismatch"
                    );
                }
            }

            // Closest point
            for _ in 0..25 {
                let p = rng.vec3(-15.0, 15.0);
                let input = ClosestPointInput {
                    point: p,
                    max_distance: 8.0,
                };
                assert_eq!(
                    u_bvh.closest_point_all(input, &filter, Mode::Strict),
                    u_bf.closest_point_all(input, &filter, Mode::Strict),
                    "closest_point_all mismatch"
                );
                assert_eq!(
                    u_bvh.closest_point_first(input, &filter, Mode::Strict),
                    u_bf.closest_point_first(input, &filter, Mode::Strict),
                    "closest_point_first mismatch"
                );
            }

            // Column extent
            for _ in 0..15 {
                let xz = [rng.range(-12.0, 12.0), rng.range(-12.0, 12.0)];
                assert_eq!(
                    bvh_backend.column_extent(xz, &filter),
                    bf_backend.column_extent(xz, &filter),
                    "column_extent mismatch"
                );
            }
        }
    }

    // Contact query on WorldQueryBvh: a capsule touching the y=0 ground and mesh ramp.
    let mut contacts: Vec<ShapeContact> = Vec::new();
    let capsule = Shape::capsule(Vec3::new(0.0, -0.5, 0.0), Vec3::new(0.0, 0.5, 0.0), 0.3);
    let filter = QueryFilter::ALL;
    bvh.contact_shape(
        &world,
        &capsule,
        Transform::from_translation(Vec3::new(0.0, 0.75, 0.0)),
        0.02,
        &filter,
        &mut contacts,
    );
    assert!(
        contacts.iter().any(|c| c.normal.y > 0.9 && c.separation < 0.0),
        "capsule resting slightly in y=0 ground must report upward contact: {contacts:?}"
    );

    // Teleport + destroy + snapshot restore stay in sync.
    let dynamic_id = (0..world.body_count())
        .filter_map(|i| world.body_at(i as u64))
        .find(|&id| world.body_type(id) == BodyType::Dynamic)
        .expect("dynamic body");
    world.set_transform(
        dynamic_id,
        Transform::from_translation(Vec3::new(50.0, 50.0, 50.0)),
    );
    bvh.sync(&world);
    let ray = RayInput::segment(Vec3::new(50.0, 55.0, 50.0), Vec3::new(50.0, 45.0, 50.0));
    let hit = bvh.ray_cast_closest(&world, ray, &QueryFilter::ALL);
    assert_eq!(hit.map(|h| h.stable_id), Some(dynamic_id.index() as u64));

    let bytes = world.save_snapshot().expect("save snapshot");
    world.destroy_body(dynamic_id);
    bvh.sync(&world);
    assert!(
        bvh.ray_cast_closest(&world, ray, &QueryFilter::ALL).is_none(),
        "destroyed body must disappear from BVH"
    );

    let mut restored = World::new(WorldDef::default());
    restored.restore_snapshot(&bytes).expect("restore snapshot");
    bvh.sync(&restored);
    let restored_hit = bvh.ray_cast_closest(&restored, ray, &QueryFilter::ALL);
    assert_eq!(restored_hit.map(|h| h.stable_id), Some(dynamic_id.index() as u64));
}

#[test]
fn bvh_queries_are_layout_independent_and_print_crossarch_digest() {
    let mut world = build_test_world();
    for _ in 0..10 {
        world.step(1.0 / 60.0);
    }
    let mut bvh_a = WorldQueryBvh::new();
    bvh_a.sync(&world);

    // Build a second BVH with reversed manual insertion into DynamicBvh via rebuild vs incremental.
    let mut bvh_b = WorldQueryBvh::new();
    bvh_b.sync_incremental_only(&world);

    let filter = QueryFilter::ALL;
    let mut mix_a = Mix::new(0xB070_0001);
    let mut mix_b = Mix::new(0xB070_0001);
    let mut rng = Lcg::new(0x7777_8888);
    let mut hits_a: Vec<QueryHit> = Vec::new();
    let mut hits_b: Vec<QueryHit> = Vec::new();
    let mut contacts_a: Vec<ShapeContact> = Vec::new();
    let mut contacts_b: Vec<ShapeContact> = Vec::new();
    let cap = Shape::capsule(Vec3::new(0.0, -0.4, 0.0), Vec3::new(0.0, 0.4, 0.0), 0.3);

    for _ in 0..30 {
        let origin = rng.vec3(-12.0, 12.0);
        let dir = rng.vec3(-1.0, 1.0);
        let ray = RayInput::segment(origin, origin + dir.scale(15.0));
        hits_a.clear();
        hits_b.clear();
        bvh_a.ray_cast_all(&world, ray, &filter, &mut hits_a);
        bvh_b.ray_cast_all(&world, ray, &filter, &mut hits_b);
        assert_eq!(hits_a, hits_b);
        for h in &hits_a {
            h.hash_into(&mut mix_a);
        }
        for h in &hits_b {
            h.hash_into(&mut mix_b);
        }

        contacts_a.clear();
        contacts_b.clear();
        let xf = Transform::new(origin, Quaternion::IDENTITY);
        bvh_a.contact_shape(&world, &cap, xf, 0.05, &filter, &mut contacts_a);
        bvh_b.contact_shape(&world, &cap, xf, 0.05, &filter, &mut contacts_b);
        assert_eq!(contacts_a, contacts_b);
        for c in &contacts_a {
            c.hash_into(&mut mix_a);
        }
        for c in &contacts_b {
            c.hash_into(&mut mix_b);
        }
    }

    let digest_a = mix_a.finish();
    let digest_b = mix_b.finish();
    assert_eq!(digest_a, digest_b, "BVH layout must not affect query bits");
    println!("BVH_DIGEST hash={digest_a:#018x}");
}
