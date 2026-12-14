// SPDX-License-Identifier: MPL-2.0
//! Time the CPU side of foliage contact (spec 141 § 15.1, ADR-11019) on a tier row: prints
//! numbers, asserts nothing.
//!
//! 1. **Pusher extraction**: `extract_foliage_pushers` over `bodies` pushers (a quarter
//!    characters with one player, a quarter dynamic balls, a quarter kinematic boxes, a quarter
//!    dynamic compounds) among 256 static colliders it must skip. The bar is ≤ 0.05 ms for 64.
//! 2. **CPU mirror**: `pushers` gameplay pushers (characters walking at 1.5 m/s in a row through
//!    the field) against `plants` plants of eight one-bone stems on a 1.2 m grid, the loop of
//!    `update_foliage_dynamics`: each pusher's swept bounds binned in the `PusherCull` grid and
//!    tested against the reach of each plant around it, then
//!    `rest_contact` (bounding cylinder, then the rest-pose bone capsules grown by the T0
//!    envelope) for the plants in reach. The Deck row is 8,192 plants and 16 pushers; the bar is
//!    ≤ 0.3 ms per tick.
//! 3. **Wind wakes** (ADR-11113): `offer_wind_wakes` over the same `bodies` (the moving rigid
//!    bodies among them offer a `Vehicle` source) and the 256 statics. No spec bar; recorded next
//!    to the extraction's.
//!
//! The median and the 90th percentile over `reps` runs are printed.
//! `cargo run --release -p regia_framework --example foliage_contact_cost -- [plants=8192]
//! [pushers=16] [bodies=64] [reps=600]`

use std::time::Instant;

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_framework::character::CharacterState;
use regia_framework::foliage_contact::{FoliagePusherHistory, extract_foliage_pushers};
use regia_framework::player::Player;
use regia_physics::{CharacterBody, Collider, ColliderShape, RigidBody, ShapeAxis, Velocity};
use regia_render::Camera;
use regia_render::foliage_dynamics::contact::{
    ContactTable, FoliagePusher, FoliagePushers, PusherCapsule, PusherCull, PusherDrive, PusherRank,
    RigidStem, rest_contact, rigid_stem_plant,
};
use regia_render::foliage_dynamics::runtime::SpeciesTable;
use regia_scene::{GlobalTransform, Transform};

const DT: f32 = 1.0 / 60.0;

fn arg(i: usize, default: usize) -> usize {
    std::env::args()
        .nth(i)
        .and_then(|a| a.parse::<usize>().ok())
        .unwrap_or(default)
}

/// Median and 90th percentile, milliseconds.
fn stats(mut ms: Vec<f64>) -> (f64, f64) {
    ms.sort_by(f64::total_cmp);
    let at = |f: f64| ms[((ms.len() - 1) as f64 * f).round() as usize];
    (at(0.5), at(0.9))
}

fn extraction(bodies: usize, reps: usize) -> (f64, f64, usize) {
    let mut world = World::new();
    world.init_resource::<FoliagePushers>();
    world.init_resource::<FoliagePusherHistory>();
    world.spawn((GlobalTransform::default(), Camera::default()));
    let at = |i: usize| Vec3::new((i % 16) as f32 * 2.0, 0.9, (i / 16) as f32 * 2.0);
    for i in 0..bodies {
        let p = at(i);
        let gt = GlobalTransform(Affine3A::from_translation(p));
        match i % 4 {
            0 => {
                let mut e = world.spawn((
                    gt,
                    CharacterBody::default(),
                    Collider {
                        shape: ColliderShape::Capsule {
                            half_height: 0.6,
                            radius: 0.3,
                            axis: ShapeAxis::Y,
                        },
                        ..Collider::default()
                    },
                    CharacterState {
                        velocity: Vec3::new(1.5, 0.0, 0.0),
                        ..CharacterState::default()
                    },
                ));
                if i == 0 {
                    e.insert(Player::default());
                }
            }
            1 => {
                world.spawn((
                    gt,
                    RigidBody::dynamic(),
                    Collider {
                        shape: ColliderShape::Sphere { radius: 0.25 },
                        ..Collider::default()
                    },
                    Velocity {
                        linear: Vec3::new(0.0, 0.0, 3.0),
                        angular: Vec3::ZERO,
                    },
                ));
            }
            2 => {
                world.spawn((
                    gt,
                    RigidBody::kinematic(),
                    Collider {
                        shape: ColliderShape::Box {
                            half_extents: Vec3::new(0.4, 0.3, 0.8),
                        },
                        ..Collider::default()
                    },
                ));
            }
            _ => {
                let child = |off: Vec3| {
                    (
                        Transform::from_translation(off),
                        ColliderShape::Box {
                            half_extents: Vec3::splat(0.2),
                        },
                    )
                };
                world.spawn((
                    gt,
                    RigidBody::dynamic(),
                    Collider {
                        shape: ColliderShape::Compound {
                            shapes: vec![
                                child(Vec3::new(-0.3, 0.0, 0.0)),
                                child(Vec3::new(0.3, 0.0, 0.0)),
                                child(Vec3::new(0.0, 0.3, 0.0)),
                            ],
                        },
                        ..Collider::default()
                    },
                ));
            }
        }
    }
    for i in 0..256 {
        world.spawn((
            GlobalTransform(Affine3A::from_translation(at(i) + Vec3::new(0.0, -1.0, 40.0))),
            Collider::default(),
        ));
    }
    let mut schedule = Schedule::default();
    schedule.add_systems(extract_foliage_pushers);
    let mut ms = Vec::with_capacity(reps);
    let mut offered = 0;
    for r in 0..reps + 30 {
        let start = Instant::now();
        schedule.run(&mut world);
        let t = start.elapsed().as_secs_f64() * 1e3;
        let mut pushers = world.resource_mut::<FoliagePushers>();
        offered = pushers.pushers.len();
        pushers.pushers.clear();
        if r >= 30 {
            ms.push(t);
        }
    }
    let (median, p90) = stats(ms);
    (median, p90, offered)
}

fn mirror(plants: usize, pushers: usize, reps: usize) -> (f64, f64, usize, usize) {
    let stems: Vec<RigidStem> = (0..8)
        .map(|i| {
            let a = std::f32::consts::TAU * i as f32 / 8.0;
            RigidStem {
                root: [0.05 * a.cos(), 0.0, 0.05 * a.sin()],
                tip: [0.3 * a.cos(), 1.1, 0.3 * a.sin()],
                radius_m: 0.012,
                mass_kg: 0.3,
                stiffness: 25.0,
            }
        })
        .collect();
    let model = rigid_stem_plant(&stems, 0.1, 1.2);
    let sp = SpeciesTable::new(&model, DT, 8);
    let table = ContactTable::new(&model, &sp);
    let side = (plants as f32).sqrt().ceil() as usize;
    let spacing = 1.2;
    let roots: Vec<Vec3> = (0..plants)
        .map(|i| {
            let (x, z) = ((i % side) as f32, (i / side) as f32);
            // A deterministic jitter, so rows do not line up with the walkers.
            let j = ((i as u32).wrapping_mul(2_654_435_761) >> 16) as f32 / 65_536.0;
            Vec3::new(x * spacing + 0.4 * j, 0.0, z * spacing + 0.4 * (1.0 - j))
        })
        .collect();
    let cyl = model.cylinder;
    let reach = cyl.radius + cyl.height + table.max_capsule_radius;
    let centre = 0.5 * side as f32 * spacing;
    let mut ms = Vec::with_capacity(reps);
    let (mut tested, mut hits) = (0usize, 0usize);
    for r in 0..reps + 30 {
        let t = r as f32 * DT;
        let walkers: Vec<FoliagePusher> = (0..pushers)
            .map(|i| {
                let x = centre - 20.0 + (1.5 * t) % 40.0;
                let z = centre - 0.5 * pushers as f32 + i as f32;
                FoliagePusher {
                    key: i as u64,
                    rank: if i == 0 {
                        PusherRank::Player
                    } else {
                        PusherRank::Character
                    },
                    drive: PusherDrive::Driven,
                    capsules: vec![PusherCapsule::new(
                        Vec3::new(x, 0.3, z),
                        Vec3::new(x, 1.5, z),
                        0.3,
                    )],
                    velocity: Vec3::new(1.5, 0.0, 0.0),
                    center: Vec3::new(x, 0.9, z),
                    mass_kg: 70.0,
                    strength: 1.0,
                    gameplay: true,
                    ..FoliagePusher::default()
                }
            })
            .collect();
        let start = Instant::now();
        let (mut n, mut h) = (0usize, 0usize);
        // As `update_foliage_dynamics`: each pusher's swept bounds once per tick, binned in the
        // cull grid; each plant tests the pushers around it.
        let bounds: Vec<(Vec3, f32)> = walkers.iter().map(|p| p.swept_bounds(DT)).collect();
        let cull = PusherCull::new(&bounds);
        let mut near = Vec::new();
        for root in &roots {
            let base = *root + Vec3::from(cyl.base);
            cull.near(base, reach, &mut near);
            for &k in &near {
                let p = &walkers[k as usize];
                n += 1;
                let local: Vec<PusherCapsule> = p.capsules.iter().map(|c| c.moved(-*root)).collect();
                if rest_contact(&sp, &table, &local, 0.1 * cyl.height).is_some() {
                    h += 1;
                }
            }
        }
        let elapsed = start.elapsed().as_secs_f64() * 1e3;
        if r >= 30 {
            ms.push(elapsed);
            tested = tested.max(n);
            hits = hits.max(h);
        }
    }
    let (median, p90) = stats(ms);
    (median, p90, tested, hits)
}

fn wakes(bodies: usize, reps: usize) -> (f64, f64, usize) {
    use regia_framework::wind_wakes::{WindWakeHistory, offer_wind_wakes};
    use regia_scene::wind_field::{WindAutoSources, WindField};
    let mut world = World::new();
    world.init_resource::<WindAutoSources>();
    world.init_resource::<WindWakeHistory>();
    world.insert_resource(WindField::default());
    for i in 0..bodies {
        let p = Vec3::new((i % 16) as f32 * 4.0, 0.9, (i / 16) as f32 * 4.0);
        let shape = match i % 3 {
            0 => ColliderShape::Sphere { radius: 0.25 },
            1 => ColliderShape::Box {
                half_extents: Vec3::new(2.0, 0.75, 1.0),
            },
            _ => ColliderShape::Capsule {
                half_height: 1.0,
                radius: 0.5,
                axis: ShapeAxis::Z,
            },
        };
        world.spawn((
            Transform::from_translation(p),
            RigidBody::kinematic(),
            Collider {
                shape,
                ..Collider::default()
            },
            Velocity {
                linear: Vec3::new(8.0, 0.0, 3.0),
                angular: Vec3::ZERO,
            },
        ));
    }
    for i in 0..256 {
        world.spawn((
            Transform::from_translation(Vec3::new(i as f32, -1.0, 80.0)),
            RigidBody::static_body(),
            Collider::default(),
        ));
    }
    let mut schedule = Schedule::default();
    schedule.add_systems(offer_wind_wakes);
    let mut ms = Vec::with_capacity(reps);
    let mut offered = 0;
    for r in 0..reps + 30 {
        let start = Instant::now();
        schedule.run(&mut world);
        let t = start.elapsed().as_secs_f64() * 1e3;
        let mut auto = world.resource_mut::<WindAutoSources>();
        offered = auto.sources.len();
        auto.sources.clear();
        if r >= 30 {
            ms.push(t);
        }
    }
    let (median, p90) = stats(ms);
    (median, p90, offered)
}

fn main() {
    let plants = arg(1, 8192).max(1);
    let pushers = arg(2, 16).max(1);
    let bodies = arg(3, 64).max(1);
    let reps = arg(4, 600).max(1);
    let (median, p90, offered) = extraction(bodies, reps);
    println!(
        "pusher extraction: {bodies} bodies ({offered} offered) among 256 statics: median {median:.4} ms, p90 {p90:.4} ms (bar 0.05 ms for 64)"
    );
    let (median, p90, tested, hits) = mirror(plants, pushers, reps);
    println!(
        "cpu mirror: {plants} plants x 8 bones, {pushers} gameplay pushers: median {median:.4} ms, p90 {p90:.4} ms per tick, up to {tested} plant tests and {hits} rest contacts (bar 0.3 ms)"
    );
    let (median, p90, offered) = wakes(bodies, reps);
    println!(
        "wind wakes: {bodies} moving bodies ({offered} offered) among 256 statics: median {median:.4} ms, p90 {p90:.4} ms"
    );
}
