// SPDX-License-Identifier: MPL-2.0
//! The sphere floaters' exact result (spec 87 § 5, ADR-1828, ADR-16720): the hull option adds a
//! second way to float a body and must not move a single bit of a scene that uses [`Floater`].
//! The reference is a verbatim copy of the force formula and the bridge without the option; both run
//! in this process, so the comparison holds on every platform whatever its math library rounds to.

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::buoyancy::BuoyancyPlugin;
use regia_physics::{
    BodyHandle, BodyKind, Collider, ColliderShape, ExternalForce, Gravity, Mass, PhysicsPlugin, PhysicsPose,
    PhysicsStep, PhysicsWorld, RigidBody,
};
use regia_scene::Transform;
use regia_terrain::WaterSettings;
use regia_terrain::water_body::float::{
    FloatContact, FloatForces, FloatPoint, FloatPose, Floater, FloaterState, MAX_FLOAT_POINTS, float_forces,
    sphere_volume, submerged_cap,
};
use regia_terrain::water_body::plugin::advance_water_clock;
use regia_terrain::water_body::query::WaterQuery;
use regia_terrain::water_body::wake::{WakeField, WakeTrail, should_inject};
use regia_terrain::water_body::{WaterBody, WaterClock, WaterLook, WaterSurface};
use smallvec::SmallVec;

/// The reference copy of `float_forces_with_contacts`.
fn reference_forces(
    floater: &Floater,
    pose: &FloatPose,
    water: impl Fn(f32, f32) -> Option<WaterSurface>,
    gravity: f32,
    mut contact: impl FnMut(FloatContact),
) -> FloatForces {
    // Drag and the submerged share use the spheres this step queries: points past the cap add
    // no force and do not dilute the share. `volume()` sums every radius, and a NaN or a negative
    // cube next to a real sphere collapses that sum (the drag scale `volume / total` then blows
    // up); the loop below skips those radii, so the divisor skips them too.
    let radii = floater
        .points
        .iter()
        .take(MAX_FLOAT_POINTS)
        .filter(|p| p.radius.is_finite() && p.radius > 0.0)
        .map(|p| p.radius);
    // A hull's low flank displaces more water as it rolls. A single ball has
    // no preferred axis, even when invalid points were supplied alongside it.
    let frame = if radii.clone().nth(1).is_some() {
        pose.rotation
    } else {
        Quat::IDENTITY
    };
    let x_axis = frame * Vec3::X;
    let z_axis = frame * Vec3::Z;
    let total = radii.map(sphere_volume).sum::<f32>().max(1.0e-12);
    let mut force = Vec3::ZERO;
    let mut torque = Vec3::ZERO;
    let mut submerged = 0.0f32;
    let mut wet = 0u32;
    for (index, point) in floater.points.iter().take(MAX_FLOAT_POINTS).enumerate() {
        let r = point.radius;
        if !(r.is_finite() && r > 0.0) {
            continue;
        }
        let p = pose.position + pose.rotation * Vec3::from_array(point.offset);
        let d = r * std::f32::consts::FRAC_1_SQRT_2;
        let dx = x_axis * d;
        let dz = z_axis * d;
        let mut velocity = None;
        let caps = [Vec3::ZERO, dx, -dx, dz, -dz].map(|offset| {
            let q = p + offset;
            let Some(s) = water(q.x, q.z) else {
                return 0.0;
            };
            if !s.miss.is_finite() || s.miss > 0.5 * r || !s.height.is_finite() {
                return 0.0;
            }
            let volume = submerged_cap(r, s.height - (q.y - r));
            if volume > 0.0 && volume.is_finite() {
                // Drag uses the center velocity, or a wet flank if the center is on sand.
                velocity.get_or_insert(s.velocity);
                volume
            } else {
                0.0
            }
        });
        let Some(velocity) = velocity else { continue };
        let [center, xp, xm, zp, zm] = caps;
        // Preserve the uniform cap exactly, including its last bit.
        let volume = if caps.iter().all(|&cap| cap == center) {
            center
        } else {
            (center + (xp + xm) + (zp + zm)) * 0.2
        };
        wet += 1;
        submerged += volume;
        let arm = p - pose.center_of_mass;
        let point_velocity = pose.linear_velocity + pose.angular_velocity.cross(arm);
        let relative = point_velocity - Vec3::from_array(velocity);
        let share = volume / total;
        let pressure = floater.fluid_density * gravity;
        let f = Vec3::new(0.0, pressure * volume, 0.0) - floater.linear_drag * share * relative;
        force += f;
        // Pair opposite caps before summing to cancel equal immersions exactly.
        let moment = dx * (xp - xm) + dz * (zp - zm);
        torque += arm.cross(f) + moment.cross(Vec3::Y) * (pressure * 0.2);
        contact(FloatContact {
            index,
            position: [p.x, p.z],
            relative: [relative.x, relative.z],
            share,
        });
    }
    torque -= floater.angular_drag * (submerged / total) * pose.angular_velocity;
    FloatForces {
        force: force.to_array(),
        torque: torque.to_array(),
        submerged_volume: submerged,
        submerged_fraction: (submerged / total).clamp(0.0, 1.0),
        wet_points: wet,
    }
}

/// The reference copy of the per-sphere wake spacing.
#[derive(Component, Default)]
struct ReferenceTrails(SmallVec<[WakeTrail; 8]>);

/// The reference copy of a wake waiting for the end of the step.
struct ReferenceEmission {
    body: Entity,
    contact: FloatContact,
    speed: f32,
}

type ReferenceQuery<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Floater,
        &'static RigidBody,
        &'static BodyHandle,
        Option<&'static mut ExternalForce>,
        Option<&'static mut FloaterState>,
        Option<&'static mut WakeTrail>,
        Option<&'static mut ReferenceTrails>,
    ),
>;

/// The reference copy of `apply_buoyancy` for bodies that carry only a [`Floater`].
fn reference_buoyancy(
    mut commands: Commands,
    physics: Res<PhysicsWorld>,
    gravity: Option<Res<Gravity>>,
    water: WaterQuery,
    mut wake_field: ResMut<WakeField>,
    settings: Option<Res<WaterSettings>>,
    mut floaters: ReferenceQuery,
) {
    let g = gravity.map_or(9.81, |g| -g.0.y);
    let tick = water.clock().tick;
    let wake_on = settings.as_deref().is_none_or(|s| s.wake);
    let origin = water.origin();
    let mut pending = SmallVec::<[FloatContact; MAX_FLOAT_POINTS]>::new();
    let mut emissions = SmallVec::<[ReferenceEmission; 16]>::new();
    for (entity, floater, body, handle, force, state, trail, points) in &mut floaters {
        if body.kind != BodyKind::Dynamic {
            continue;
        }
        let Some(rb) = physics.body_snapshot(*handle) else {
            continue;
        };
        let position = rb.translation;
        let pose = FloatPose {
            position,
            rotation: rb.rotation,
            center_of_mass: rb.center_of_mass,
            linear_velocity: rb.linear_velocity,
            angular_velocity: rb.angular_velocity,
        };
        // The float forces read the same waked surface the injection writes, so the wake is passed
        // in from the mutable field rather than held inside `WaterQuery` (which would clash with the
        // `ResMut` here).
        let wake = wake_on.then_some(&*wake_field);
        pending.clear();
        let out = reference_forces(
            floater,
            &pose,
            |x, z| water.surface(x, z, wake).map(|(_, s)| s),
            g,
            |contact| {
                if wake_on {
                    pending.push(contact)
                }
            },
        );
        // Spec 87 § 5.2: the bridge removes the force it wrote when the body leaves the water.
        // `was_wet` means the last step wrote a wet force, so a force a host puts on a body that
        // stays dry is left alone.
        let was_wet = state.as_ref().is_some_and(|s| s.forces.wet_points > 0);
        if out.wet_points == 0 {
            if was_wet && force.is_some() {
                commands.entity(entity).remove::<ExternalForce>();
            }
        } else {
            let next = ExternalForce {
                force: Vec3::from_array(out.force),
                torque: Vec3::from_array(out.torque),
            };
            match force {
                Some(mut current) => {
                    current.set_if_neq(next);
                }
                None => {
                    commands.entity(entity).insert(next);
                }
            }
            if wake_on {
                let mut fresh = ReferenceTrails::default();
                let mut points = points;
                let trails = points.as_deref_mut().unwrap_or(&mut fresh);
                trails
                    .0
                    .resize(floater.points.len().min(MAX_FLOAT_POINTS), WakeTrail::default());
                let mut emitted = false;
                for contact in &pending {
                    let last = &mut trails.0[contact.index];
                    let pos = [contact.position[0] + origin[0], contact.position[1] + origin[2]];
                    let [vx, vz] = contact.relative;
                    let speed = (vx * vx + vz * vz).sqrt();
                    if !speed.is_finite() || speed <= 1.0e-3 || !pos.iter().all(|c| c.is_finite()) {
                        continue;
                    }
                    if tick >= last.last_tick && !should_inject(last, pos) {
                        continue;
                    }
                    emissions.push(ReferenceEmission {
                        body: entity,
                        contact: FloatContact {
                            position: pos,
                            ..*contact
                        },
                        speed,
                    });
                    *last = WakeTrail {
                        last_pos: pos,
                        last_tick: tick,
                    };
                    emitted = true;
                }
                if emitted {
                    if points.is_none() {
                        commands.entity(entity).insert(fresh);
                    }
                    let next = WakeTrail {
                        last_pos: [position.x + origin[0], position.z + origin[2]],
                        last_tick: tick,
                    };
                    if let Some(mut trail) = trail {
                        *trail = next;
                    } else {
                        commands.entity(entity).insert(next);
                    }
                }
            }
        }
        let next_state = FloaterState { forces: out, tick };
        match state {
            Some(mut current) => *current = next_state,
            None => {
                commands.entity(entity).insert(next_state);
            }
        }
    }
    // Archetype moves must not decide the summation order or which ring is evicted.
    emissions.sort_unstable_by_key(|e| (e.body, e.contact.index));
    for emission in emissions {
        let c = emission.contact;
        wake_field.inject(c.position, c.relative, emission.speed, c.share, tick);
    }
}

/// FNV-1a over the bit patterns.
fn hash(values: impl IntoIterator<Item = f32>) -> u64 {
    values
        .into_iter()
        .flat_map(|v| v.to_bits().to_le_bytes())
        .fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
}

fn forces(f: &FloatForces) -> impl Iterator<Item = f32> {
    f.force
        .into_iter()
        .chain(f.torque)
        .chain([f.submerged_volume, f.submerged_fraction])
        .chain([f.wet_points as f32])
}

/// Eight spheres at the corners of a raft. Every number is a literal, so the scene does not depend
/// on a platform's math library.
fn raft() -> Floater {
    let mut points = Vec::new();
    for x in [-0.75, 0.75] {
        for y in [-0.125, 0.125] {
            for z in [-0.5, 0.5] {
                points.push(FloatPoint {
                    offset: [x, y, z],
                    radius: 0.25,
                });
            }
        }
    }
    Floater {
        points,
        fluid_density: 1000.0,
        linear_drag: 900.0,
        angular_drag: 300.0,
    }
}

fn lake() -> WaterBody {
    WaterBody::plane([0.0, 2.0, 0.0], [50.0, 50.0], WaterLook::lake())
}

/// A 3-4-5 rotation: exact components, no trigonometry.
fn tilt() -> Quat {
    Quat::from_xyzw(0.0, 0.0, 0.28, 0.96)
}

#[test]
fn float_forces_keeps_its_bits() {
    let lake = lake();
    let water = |x: f32, z: f32| lake.surface(x, z, &WaterClock::default());
    let mut wet = 0;
    for y in [1.0f32, 1.75, 2.0, 2.25, 4.0] {
        let pose = FloatPose {
            position: Vec3::new(3.0, y, -1.0),
            rotation: tilt(),
            center_of_mass: Vec3::new(3.0, y - 0.0625, -1.0),
            linear_velocity: Vec3::new(0.5, -0.25, 0.125),
            angular_velocity: Vec3::new(0.25, 0.5, -0.75),
        };
        let out = float_forces(&raft(), &pose, water, 9.81);
        let reference = reference_forces(&raft(), &pose, water, 9.81, |_| {});
        wet += out.wet_points;
        assert_eq!(
            hash(forces(&out)),
            hash(forces(&reference)),
            "float_forces changed at y = {y}: {out:?}, reference {reference:?}"
        );
    }
    assert!(wet > 0, "no sphere touched the water");
}

/// Two rafts dropped on the lake for 4 s with `add_bridge` as the buoyancy: the hash of their poses
/// and forces every 20 steps, and the most spheres that were wet at once.
fn run_scene(add_bridge: impl FnOnce(&mut App)) -> (u64, u32) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins(PhysicsPlugin);
    add_bridge(&mut app);
    app.world_mut().spawn(lake());
    let bodies = [
        (Vec3::new(3.0, 2.75, -1.0), 250.0f32),
        (Vec3::new(-6.0, 3.5, 4.0), 400.0),
    ]
    .map(|(at, mass)| {
        app.world_mut()
            .spawn((
                Transform {
                    translation: at,
                    rotation: tilt(),
                    ..Transform::default()
                },
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(1.0, 0.25, 0.75),
                    },
                    ..Collider::default()
                },
                Mass::Explicit {
                    mass,
                    center_of_mass: Vec3::ZERO,
                    principal_inertia: Vec3::new(60.0, 130.0, 90.0),
                },
                raft(),
            ))
            .id()
    });
    let mut all = Vec::new();
    let mut most_wet = 0;
    for step in 0..240 {
        app.update();
        if step % 20 != 19 {
            continue;
        }
        for body in bodies {
            let pose = app.world().get::<PhysicsPose>(body).expect("a stepped body");
            let state = app.world().get::<FloaterState>(body).expect("a floater state");
            all.extend(pose.translation.to_array());
            all.extend(pose.rotation.to_array());
            all.extend(forces(&state.forces));
            most_wet = most_wet.max(state.forces.wet_points);
        }
    }
    (hash(all), most_wet)
}

#[test]
fn a_floater_scene_keeps_its_bits() {
    let (scene, wet) = run_scene(|app| {
        app.add_plugins(BuoyancyPlugin);
    });
    let (reference, _) = run_scene(|app| {
        app.init_resource::<WakeField>().add_systems(
            FixedUpdate,
            reference_buoyancy.after(advance_water_clock).before(PhysicsStep),
        );
    });
    eprintln!("sphere scene {scene:016x}, reference {reference:016x}");
    assert!(wet > 0, "no raft touched the water");
    assert_eq!(scene, reference, "a scene with sphere floaters changed");
}
