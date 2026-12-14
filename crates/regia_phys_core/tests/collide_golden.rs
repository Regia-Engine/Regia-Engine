// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast goldens for `regia_phys_core::collide` (ADR-14310).
//!
//! Each scenario runs fixed seeded inputs in both [`Mode::Strict`] and [`Mode::Fast`], asserts both
//! modes produce the exact same hash, and checks the hash against a locked constant. Every test
//! prints one `PLATFORM LEGS:` line so x86-64, aarch64 and downstream platform legs can be compared
//! from test logs.

#[path = "support/rng.rs"]
mod rng;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::broad::{OrderedPairs, SortedCellBroadphase};
use regia_phys_core::collide::pair::{sphere_part, sphere_sphere};
use regia_phys_core::collide::pool::{Geom, GeomPool, box_part, geom_of, segment_part};
use regia_phys_core::collide::sat::{PairMemo, narrow, part_part_supported};
use regia_phys_core::collide::shape::{ColliderShape, HullRegistry, bounds_of};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactLimits, ContactParams};
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::types::Basis3;
use rng::Rng;

const REFERENCE_FACE_SLACK: f32 = 1e-4;

const TAG: u64 = u64::from_le_bytes(*b"RGCOLGLD");

// Exact scenario outputs detect cross-target arithmetic changes.
const LOCKED_SPHERE_PART: u64 = 0x6355_9ce8_8535_f489;
const LOCKED_SAT_MODES: u64 = 0x8877_1709_415d_bd6f;
const LOCKED_BROADPHASE_CROWD: u64 = 0x8130_6ed3_4164_2827;

fn rand_vec(rng: &mut Rng, span: f32) -> Vec3 {
    Vec3::new(
        (rng.f32() * 2.0 - 1.0) * span,
        (rng.f32() * 2.0 - 1.0) * span,
        (rng.f32() * 2.0 - 1.0) * span,
    )
}

fn rand_basis(rng: &mut Rng) -> Basis3 {
    let (sy, cy) = sin_cos_small((rng.f32() * 2.0 - 1.0) * 0.7);
    let (sp, cp) = sin_cos_small((rng.f32() * 2.0 - 1.0) * 0.4);
    Basis3 {
        right: Vec3::new(cy, 0.0, -sy),
        up: Vec3::new(-sy * sp, cp, -cy * sp),
        front: Vec3::new(sy * cp, sp, cy * cp),
    }
}

fn mix_contact(mix: &mut Mix, c: Option<(Vec3, f32)>) {
    match c {
        None => mix.u64(0),
        Some((n, d)) => {
            mix.u64(1);
            mix.f32(n.x);
            mix.f32(n.y);
            mix.f32(n.z);
            mix.f32(d);
        }
    }
}

fn run_sphere_and_part(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0xC011_0001);
    let mut mix = Mix::new_raw(TAG ^ 1);
    for i in 0..400usize {
        let up = if i.is_multiple_of(3) { Vec3::Z } else { Vec3::Y };
        let ca = rand_vec(&mut rng, 15.0);
        let cb = if i.is_multiple_of(11) {
            ca
        } else {
            ca + rand_vec(&mut rng, 4.0)
        };
        let ra = 0.4 + rng.f32() * 2.0;
        let rb = 0.4 + rng.f32() * 2.0;
        mix_contact(&mut mix, sphere_sphere(ca, ra, cb, rb, i, up));

        let rot = rand_basis(&mut rng);
        let part = box_part(
            &rot,
            [rng.f32() - 0.5, rng.f32() - 0.5, rng.f32() - 0.5],
            [
                0.5 + rng.f32() * 2.0,
                0.5 + rng.f32() * 1.5,
                0.5 + rng.f32() * 2.0,
            ],
        );
        let q = rand_vec(&mut rng, 4.5);
        mix_contact(&mut mix, sphere_part(q, ra, &part));

        let seg = segment_part(q, rand_vec(&mut rng, 8.0), Vec3::ZERO, &part, 0.25);
        match seg {
            None => mix.u64(0),
            Some(t) => {
                mix.u64(1);
                mix.f32(t);
            }
        }

        let (lo, hi) = bounds_of(
            ca,
            &rot,
            ColliderShape::Box {
                centre: [0.1, -0.2, 0.3],
                half: [ra, rb, 1.0],
            },
        );
        for v in lo.into_iter().chain(hi) {
            mix.f32(v);
        }
    }
    mix.finish()
}

fn run_sat_face_and_edge(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0xC011_0002);
    let mut mix = Mix::new_raw(TAG ^ 2);
    for edge_axes in [false, true] {
        let mut stats_cached = CollisionStats::default();
        let mut stats_plain = CollisionStats::default();
        for i in 0..300usize {
            let rot_a = rand_basis(&mut rng);
            let rot_b = rand_basis(&mut rng);
            let a = box_part(
                &rot_a,
                [rng.f32() - 0.5, rng.f32() - 0.5, rng.f32() - 0.5],
                [
                    0.5 + rng.f32() * 2.0,
                    0.5 + rng.f32() * 1.5,
                    0.5 + rng.f32() * 2.0,
                ],
            );
            let b = box_part(
                &rot_b,
                [rng.f32() - 0.5, rng.f32() - 0.5, rng.f32() - 0.5],
                [
                    0.5 + rng.f32() * 2.0,
                    0.5 + rng.f32() * 1.5,
                    0.5 + rng.f32() * 2.0,
                ],
            );
            let mut memo_c = regia_phys_core::collide::sat::SeparatorMemo::with_enabled(true);
            let mut memo_p = regia_phys_core::collide::sat::SeparatorMemo::with_enabled(false);
            let mut sup = regia_phys_core::collide::sat::Supports::default();
            let base = rand_vec(&mut rng, 4.5);
            for step in 0..3 {
                let rel = base + Vec3::new(step as f32 * 0.25, 0.0, -(step as f32) * 0.2);
                let sbuf = sup.of((0, 0), a.planes.len() + b.planes.len());
                let c = part_part_supported(
                    (&a, &b),
                    rel,
                    (0, 0),
                    &mut memo_c,
                    sbuf,
                    &mut stats_cached,
                    edge_axes,
                );
                let p = part_part_supported(
                    (&a, &b),
                    rel,
                    (0, 0),
                    &mut memo_p,
                    &mut [],
                    &mut stats_plain,
                    edge_axes,
                );
                assert_eq!(
                    c.map(|(n, d)| [n.x.to_bits(), n.y.to_bits(), n.z.to_bits(), d.to_bits()]),
                    p.map(|(n, d)| [n.x.to_bits(), n.y.to_bits(), n.z.to_bits(), d.to_bits()]),
                    "edge_axes={edge_axes} i={i} step={step}"
                );
                mix_contact(&mut mix, c);
            }
        }
    }
    mix.finish()
}

fn two_part_model() -> CollisionModel {
    let corners = |lo: [f32; 3], hi: [f32; 3]| -> Vec<[f32; 3]> {
        let mut v = Vec::with_capacity(8);
        for x in [lo[0], hi[0]] {
            for y in [lo[1], hi[1]] {
                for z in [lo[2], hi[2]] {
                    v.push([x, y, z]);
                }
            }
        }
        v
    };
    let hp = HullParams::default();
    let p0 =
        ConvexPart::from_points("main", &corners([-1.2, -1.0, -2.0], [1.2, 1.0, 2.0]), &hp).expect("main");
    let p1 = ConvexPart::from_points("pod", &corners([1.8, 0.0, -0.8], [3.0, 0.9, 0.8]), &hp).expect("pod");
    CollisionModel::from_parts(vec![p0, p1]).expect("model")
}

fn run_broadphase_and_crowd(mode: Mode, sphere_face_slack: f32) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0xC011_0003);
    let model = two_part_model();
    let mut registry = HullRegistry::new();
    registry.register("unit", model.clone());

    let params = ContactParams {
        cell: 12.0,
        separator_cache: true,
        edge_axes: false,
        up: Vec3::Y,
        collided_speed2: 0.0,
        limits: ContactLimits::default(),
        sphere_face_slack,
    };

    let mut bodies = Vec::with_capacity(64);
    for i in 0..64u32 {
        let pos = Vec3::new(
            (rng.f32() * 2.0 - 1.0) * 18.0,
            (rng.f32() * 2.0 - 1.0) * 1.5,
            (rng.f32() * 2.0 - 1.0) * 18.0,
        );
        let rot = rand_basis(&mut rng);
        let shape = match i % 3 {
            0 => ColliderShape::Hull {
                centre: model.centre,
                radius: model.radius,
                wall: model.radius,
            },
            1 => ColliderShape::Box {
                centre: [0.0; 3],
                half: [1.5, 1.0, 2.0],
            },
            _ => ColliderShape::Sphere { radius: 1.6 },
        };
        bodies.push(CollideBody::new(
            EntityId {
                index: i,
                generation: 0,
            },
            pos,
            rot,
            shape,
            1.0,
            !i.is_multiple_of(8),
            i,
        ));
    }

    let mut bp = SortedCellBroadphase::from_params(&params);
    let mut pool = GeomPool::default();
    let mut memo = PairMemo::default();
    let mut pairs = Vec::new();
    let mut mix = Mix::new_raw(TAG ^ 3);
    mix.u64(registry.fingerprint().expect("fingerprint"));

    for _step in 0..24 {
        for b in &mut bodies {
            if b.moving {
                b.start = b.position;
                b.position -= Vec3::new(b.position.x * 0.03, 0.0, b.position.z * 0.03);
                b.update_bounds();
            }
        }
        let mut stats = CollisionStats {
            bodies: bodies.len(),
            ..CollisionStats::default()
        };
        bp.ordered_pairs(&bodies, &mut pairs);
        mix.u64(pairs.len() as u64);
        for &(a, b) in &pairs {
            mix.u64((u64::from(a) << 32) | u64::from(b));
        }

        let mut geoms = pool.take_slots(bodies.len());
        for &(a, b) in &pairs {
            for i in [a as usize, b as usize] {
                if geoms[i].is_none() {
                    let body = &bodies[i];
                    let g = match (body.shape, registry.get_arc("unit")) {
                        (ColliderShape::Hull { .. }, Some(m)) => {
                            Geom::parts(pool.hull(i, body.id, m, &body.rotation, &mut stats))
                        }
                        _ => geom_of(body, None, &mut pool),
                    };
                    geoms[i] = Some(g);
                }
            }
        }

        for &(a, b) in &pairs {
            let (ia, ib) = (a as usize, b as usize);
            memo.reset(&params);
            let (Some(ga), Some(gb)) = (&geoms[ia], &geoms[ib]) else {
                continue;
            };
            let hit = narrow(
                (&bodies[ia], ga),
                (&bodies[ib], gb),
                ia + ib,
                (None, None),
                &params,
                &mut memo,
                &mut stats,
            );
            mix_contact(&mut mix, hit);
            if let Some((n, depth)) = hit {
                if bodies[ia].moving && bodies[ib].moving {
                    let half = n.scale(depth * 0.5);
                    bodies[ia].position -= half;
                    bodies[ib].position += half;
                } else if bodies[ia].moving {
                    bodies[ia].position -= n.scale(depth);
                } else if bodies[ib].moving {
                    bodies[ib].position += n.scale(depth);
                }
                bodies[ia].update_bounds();
                bodies[ib].update_bounds();
            }
        }
        pool.recycle(&mut geoms);
        pool.put_slots(geoms);
        bodies.as_slice().hash_into(&mut mix);
    }

    mix.finish()
}

#[test]
fn collide_sphere_and_part_golden() {
    let strict = run_sphere_and_part(Mode::Strict);
    let fast = run_sphere_and_part(Mode::Fast);
    println!("PLATFORM LEGS: collide_sphere_and_part_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_SPHERE_PART,
        "collide_sphere_and_part_golden moved: got 0x{strict:016x}"
    );
}

#[test]
fn collide_sat_face_and_edge_golden() {
    let strict = run_sat_face_and_edge(Mode::Strict);
    let fast = run_sat_face_and_edge(Mode::Fast);
    println!("PLATFORM LEGS: collide_sat_face_and_edge_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_SAT_MODES,
        "collide_sat_face_and_edge_golden moved: got 0x{strict:016x}"
    );
}

#[test]
fn collide_broadphase_and_crowd_golden() {
    let strict = run_broadphase_and_crowd(Mode::Strict, REFERENCE_FACE_SLACK);
    let fast = run_broadphase_and_crowd(Mode::Fast, REFERENCE_FACE_SLACK);
    println!("PLATFORM LEGS: collide_broadphase_and_crowd_golden 0x{strict:016x}");
    assert_eq!(strict, fast, "Strict and Fast diverged");
    assert_eq!(
        strict, LOCKED_BROADPHASE_CROWD,
        "collide_broadphase_and_crowd_golden moved: got 0x{strict:016x}"
    );
}

#[test]
fn exact_default_crowd_is_repeatable_in_strict_and_fast() {
    let slack = ContactParams::default().sphere_face_slack;
    assert_eq!(slack, 0.0);
    let strict = run_broadphase_and_crowd(Mode::Strict, slack);
    assert_eq!(strict, run_broadphase_and_crowd(Mode::Strict, slack));
    assert_eq!(strict, run_broadphase_and_crowd(Mode::Fast, slack));
    assert_ne!(
        strict,
        run_broadphase_and_crowd(Mode::Strict, REFERENCE_FACE_SLACK)
    );
}
