// SPDX-License-Identifier: MPL-2.0
//! Strict and Fast goldens for the hookable contact step `collide::step::step_contacts`
//! (ADR-14454).
//!
//! Each scenario runs fixed seeded inputs in both [`Mode::Strict`] and [`Mode::Fast`], asserts both
//! modes produce the exact same hash, and checks the hash against a locked constant. Every test
//! prints one `PLATFORM LEGS:` line so x86-64, aarch64 and downstream platform legs can be compared
//! from test logs.

#[path = "support/rng.rs"]
mod rng;

use std::sync::Arc;

use regia_phys_core::arena::EntityId;
use regia_phys_core::collide::response::{
    ContactHooks, ContactPolicy, PairResponse, ResponseParams, ResponseRule, StepParams,
};
use regia_phys_core::collide::shape::ColliderShape;
use regia_phys_core::collide::step::{ContactScratch, ContactStatics, step_contacts};
use regia_phys_core::collide::{CollideBody, CollisionStats, ContactParams};
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::portable::sin_cos_small;
use regia_phys_core::types::Basis3;
use rng::Rng;

const TAG: u64 = u64::from_le_bytes(*b"RGCSTGLD");

// Locked on x86-64 Linux and verified bit-identical on aarch64 under qemu-user.
const LOCKED_STEP_CROWD_LEGACY: u64 = 0x63be_a746_971b_40f1;
const LOCKED_STEP_CROWD_ENERGY_SAFE: u64 = 0x2037_0ec9_96b1_12d7;
const LOCKED_STEP_PILE_ON_FLOOR: u64 = 0xc717_0ab5_974d_702a;

/// Body payload: whether a hull body uses the shared two-part model.
type Body = CollideBody<bool>;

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
    let p1 = ConvexPart::from_points("side", &corners([1.8, 0.0, -0.8], [3.0, 0.9, 0.8]), &hp).expect("side");
    CollisionModel::from_parts(vec![p0, p1]).expect("model")
}

/// Hooks with a shared hull, softer moving-moving restitution, a skipped share for every 7th id and
/// a custom response for every 11th id pair sum.
struct GoldenHooks {
    model: Arc<CollisionModel>,
    outcomes: u64,
}

impl ContactPolicy<bool> for GoldenHooks {}

impl ContactHooks<bool> for GoldenHooks {
    fn hull(&self, body: &Body) -> Option<Arc<CollisionModel>> {
        body.user.then(|| Arc::clone(&self.model))
    }

    fn pair_response(&mut self, a: &Body, b: &Body, base: PairResponse) -> PairResponse {
        let restitution = if a.moving && b.moving {
            0.35
        } else {
            base.restitution
        };
        PairResponse {
            restitution,
            share: [!a.id.index.is_multiple_of(7), !b.id.index.is_multiple_of(7)],
            custom: (a.id.index + b.id.index).is_multiple_of(11),
            ..base
        }
    }

    fn custom_response(
        &mut self,
        a: &mut Body,
        b: &mut Body,
        contact: regia_phys_core::collide::PairContact,
        closing: f32,
    ) -> (f32, f32) {
        // Stop the approach of both bodies along the contact direction.
        if closing <= 0.0 {
            return (0.0, 0.0);
        }
        let dv = contact.dir.scale(closing * 0.5);
        if a.moving {
            a.velocity -= dv;
        }
        if b.moving {
            b.velocity += dv;
        }
        (closing, closing)
    }

    fn on_pair(&mut self, _bodies: &[Body], outcome: &regia_phys_core::collide::response::PairOutcome) {
        self.outcomes = self
            .outcomes
            .wrapping_mul(0x0100_0000_01b3)
            .wrapping_add(u64::from(outcome.impulse.to_bits()) ^ ((outcome.a as u64) << 40));
    }
}

/// A walled square world with a sloped floor.
struct Arena;

impl ContactStatics for Arena {
    fn bounds(&self) -> Option<[f32; 4]> {
        Some([-30.0, 30.0, -30.0, 30.0])
    }

    fn floor_after_motion(&self, _from: Vec3, to: Vec3) -> f32 {
        0.5 + to.x * 0.02
    }
}

fn params(rule: ResponseRule) -> StepParams {
    StepParams {
        contact: ContactParams {
            cell: 12.0,
            separator_cache: true,
            collided_speed2: 9.0,
            // The locked hashes were recorded with the `1e-4 * (1 + radius)` sphere-part face
            // tolerance.
            sphere_face_slack: 1e-4,
            ..ContactParams::default()
        },
        response: ResponseParams {
            restitution: 1.25,
            friction: 0.4,
            keep: 0.1,
            rest_speed: 0.75,
            rule,
            ..ResponseParams::default()
        },
    }
}

fn mix_step(mix: &mut Mix, stats: &CollisionStats, scratch: &ContactScratch, bodies: &[Body]) {
    mix.u64(stats.pairs as u64);
    mix.u64(stats.contacts as u64);
    mix.f32(stats.max_depth);
    for r in scratch.records() {
        mix.u64((u64::from(r.a.index) << 32) | u64::from(r.b.index));
        for v in [
            r.normal.x,
            r.normal.y,
            r.normal.z,
            r.point.x,
            r.point.y,
            r.point.z,
            r.penetration,
            r.closing_speed,
            r.normal_impulse,
        ] {
            mix.f32(v);
        }
    }
    for i in scratch.impacts() {
        mix.u64((u64::from(i.a.index) << 32) | u64::from(i.b.index));
        mix.f32(i.speed2);
    }
    for b in bodies {
        for v in [
            b.position.x,
            b.position.y,
            b.position.z,
            b.velocity.x,
            b.velocity.y,
            b.velocity.z,
        ] {
            mix.f32(v);
        }
    }
}

fn run_crowd(mode: Mode, rule: ResponseRule, seed: u64) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(seed);
    let model = Arc::new(two_part_model());
    let mut bodies: Vec<Body> = (0..48u32)
        .map(|i| {
            let pos = Vec3::new(
                (rng.f32() * 2.0 - 1.0) * 20.0,
                0.5 + rng.f32() * 3.0,
                (rng.f32() * 2.0 - 1.0) * 20.0,
            );
            let rot = rand_basis(&mut rng);
            let (shape, hull) = match i % 3 {
                0 => (
                    ColliderShape::Hull {
                        centre: model.centre,
                        radius: model.radius,
                        wall: 1.5,
                    },
                    true,
                ),
                1 => (
                    ColliderShape::Box {
                        centre: [0.0; 3],
                        half: [1.5, 1.0, 2.0],
                    },
                    false,
                ),
                _ => (ColliderShape::Sphere { radius: 1.6 }, false),
            };
            let id = EntityId {
                index: (i * 13) % 48 + 1,
                generation: 0,
            };
            let mut b = CollideBody::new(
                id,
                pos,
                rot,
                shape,
                800.0 + i as f32 * 25.0,
                !i.is_multiple_of(9),
                hull,
            );
            if b.moving {
                b.velocity = rand_vec(&mut rng, 12.0);
            }
            b
        })
        .collect();
    let step = params(rule);
    let mut hooks = GoldenHooks {
        model: Arc::clone(&model),
        outcomes: 0,
    };
    let mut scratch = ContactScratch::new();
    let mut mix = Mix::new_raw(TAG ^ seed);
    let dt = 1.0 / 30.0;
    for tick in 0..90u32 {
        for b in bodies.iter_mut().filter(|b| b.moving) {
            // Pull toward the center so the crowd keeps meeting.
            let pull = Vec3::new(-b.position.x, 0.0, -b.position.z).scale(0.6 * dt);
            b.velocity = b.velocity + pull - Vec3::new(0.0, 9.81 * dt, 0.0);
            b.start = b.position;
            b.position += b.velocity.scale(dt);
        }
        if tick == 45 {
            // One body far beyond the correction budget.
            if let Some(b) = bodies.iter_mut().find(|b| b.moving) {
                b.position += Vec3::new(500.0, 0.0, 0.0);
            }
        }
        let stats = step_contacts(&mut bodies, &Arena, &step, &mut hooks, &mut scratch);
        mix_step(&mut mix, &stats, &scratch, &bodies);
    }
    mix.u64(hooks.outcomes);
    mix.finish()
}

fn run_pile(mode: Mode) -> u64 {
    let _fp = mode.enter_step();
    let mut rng = Rng::new(0xC511_0003);
    let model = Arc::new(two_part_model());
    let mut bodies: Vec<Body> = (0..24u32)
        .map(|i| {
            let pos = Vec3::new(rng.f32() * 0.5, 0.5 + i as f32 * 0.25, rng.f32() * 0.5);
            let shape = if i % 2 == 0 {
                ColliderShape::Sphere { radius: 0.6 }
            } else {
                ColliderShape::Box {
                    centre: [0.0; 3],
                    half: [0.5, 0.4, 0.6],
                }
            };
            let id = EntityId {
                index: 100 - i,
                generation: 0,
            };
            CollideBody::new(id, pos, Basis3::IDENTITY, shape, 50.0, true, false)
        })
        .collect();
    let step = params(ResponseRule::EnergySafe);
    let mut hooks = GoldenHooks { model, outcomes: 0 };
    let mut scratch = ContactScratch::new();
    let mut mix = Mix::new_raw(TAG ^ 3);
    let dt = 1.0 / 60.0;
    for _ in 0..240 {
        for b in &mut bodies {
            b.velocity = (b.velocity - Vec3::new(0.0, 9.81 * dt, 0.0)).scale(0.97);
            b.start = b.position;
            b.position += b.velocity.scale(dt);
        }
        let stats = step_contacts(&mut bodies, &Arena, &step, &mut hooks, &mut scratch);
        mix_step(&mut mix, &stats, &scratch, &bodies);
    }
    mix.u64(hooks.outcomes);
    mix.finish()
}

fn check(name: &str, strict: u64, fast: u64, locked: u64) {
    println!("PLATFORM LEGS: {name} 0x{strict:016x}");
    assert_eq!(strict, fast, "{name}: Strict and Fast diverged");
    assert_eq!(strict, locked, "{name} moved: got 0x{strict:016x}");
}

#[test]
fn collide_step_crowd_legacy_golden() {
    let strict = run_crowd(Mode::Strict, ResponseRule::Legacy, 0xC511_0001);
    let fast = run_crowd(Mode::Fast, ResponseRule::Legacy, 0xC511_0001);
    check(
        "collide_step_crowd_legacy_golden",
        strict,
        fast,
        LOCKED_STEP_CROWD_LEGACY,
    );
}

#[test]
fn collide_step_crowd_energy_safe_golden() {
    let strict = run_crowd(Mode::Strict, ResponseRule::EnergySafe, 0xC511_0002);
    let fast = run_crowd(Mode::Fast, ResponseRule::EnergySafe, 0xC511_0002);
    check(
        "collide_step_crowd_energy_safe_golden",
        strict,
        fast,
        LOCKED_STEP_CROWD_ENERGY_SAFE,
    );
}

#[test]
fn collide_step_pile_on_floor_golden() {
    let strict = run_pile(Mode::Strict);
    let fast = run_pile(Mode::Fast);
    check(
        "collide_step_pile_on_floor_golden",
        strict,
        fast,
        LOCKED_STEP_PILE_ON_FLOOR,
    );
}
