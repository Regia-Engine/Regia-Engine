// SPDX-License-Identifier: MPL-2.0
//! Large rocks thrown by ground bursts (ADR-17542, `book/agents/explosion-boulders.md`).
//!
//! With [`BoulderPlugin`] every [`ExplosionEvent`] on solid ground also throws a few large rocks
//! ([`law`]) as ordinary `regia_physics` bodies with continuous collision. They bounce, roll, sleep
//! and stay. A later explosion wakes and throws them when its blast front
//! ([`regia_core::blast_front`]) reaches each one, with the push every other body gets from
//! [`apply_explosions`]. The many small stones stay on the closed-form path of `regia_vfx`
//! ([`look`]), which also draws the rocks and their optional glow.
//!
//! ```text
//! FixedUpdate: apply_explosions → drive_boulders → brake_boulders → PhysicsStep
//! ```
//!
//! **Cap.** At most [`BoulderSettings::max`] rocks exist. A new blast makes room by removing rocks
//! of the oldest blast first and, within a blast, the farthest from the viewers first. A rock in
//! a [`BoulderViews`] cone is never removed; the new blast throws fewer instead.
//!
//! **Authority.** The rule of [`super`]: only an authoritative world throws, pushes and removes
//! rocks. A replica does none of it and only plays the small stones. Nothing here is replicated:
//! not the rocks, their poses, their temperature or their removal. A game that wants them on
//! clients replicates the bodies itself.
//!
//! **Determinism.** Launches use the deterministic kernels, a seed and the fixed step only, so
//! the same explosions give the same rocks. Removal reads the views: a lockstep game sets
//! [`BoulderViews::follow_cameras`] to `false` and fills the views from simulated state.

pub mod law;
#[cfg(feature = "client")]
pub mod look;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use regia_app::FixedTime;
use regia_app::prelude::*;
use regia_core::blast_front::BlastFront;
use regia_core::math::{Quat, Vec3, det_sin_cos};
use regia_physics::destruction::{Authority, Destruction, DestructionChunk};
use regia_physics::{
    BodyHandle, Collider, ColliderShape, CombineRule, ExternalImpulse, Gravity, PhysicsQuery, PhysicsStep,
    PhysicsWorld, QueryFilter, RigidBody, Velocity,
};
use regia_scene::Transform;
use regia_scene::level::{LevelManager, LevelMember};
use regia_scene::streaming::{OriginShifted, StreamSet};

use super::apply::{KindQuery, body_facts, occluded, own_entities, push_of};
use super::{Explosion, ExplosionEvent, ExplosionSettings, OCCLUSION_MARGIN, Occlusion, apply_explosions};
use crate::destruction_debris::DebrisBudget;
use crate::physics_wind::{SEA_LEVEL_AIR_DENSITY, WindDrag, drag_velocity};

/// Most rocks [`BoulderSettings::max`] may allow.
pub const MAX_BOULDERS: u32 = 1_000;
/// Friction of rock on ground.
const FRICTION: f32 = 0.7;
/// Bounce of rock on ground: the normal restitution of rockfall on soil and talus.
const RESTITUTION: f32 = 0.3;
/// Rolling resistance, as angular damping (1/s).
const ROLL_DAMPING: f32 = 0.5;
/// Below this speed (m/s) air drag on a rock is under a hundredth of its weight.
const DRAG_FLOOR_M_S: f32 = 5.0;
/// A rock this far (metres) under the ground it left has fallen out of the world.
const LOST_DEPTH_M: f32 = 500.0;
/// Marks a blast's id in a shared [`DebrisBudget`], apart from the break sequence numbers.
const BUDGET_ID: u64 = 1 << 63;

/// How hot thrown rocks are.
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct BoulderGlow {
    /// Temperature at launch, kelvin (basalt melts at about 1 270 to 1 470).
    pub start_k: f32,
    /// Hot share of the rock, above 0 to 1: 1 is hot right through and glows for an hour, a
    /// heated skin for a minute or two.
    pub hot_share: f32,
}

impl Default for BoulderGlow {
    fn default() -> Self {
        Self {
            start_k: 1_400.0,
            hot_share: 0.05,
        }
    }
}

/// What a blast throws and how much of it stays.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Reflect)]
#[reflect(Resource, Default)]
pub struct BoulderSettings {
    /// Rocks one blast may throw. A [`DebrisBudget`] in the world caps this further.
    pub per_blast: u32,
    /// Rocks that may exist at once (at most [`MAX_BOULDERS`]).
    pub max: u32,
    /// Shortest longest axis of a rigid rock, metres; anything smaller is a closed-form stone.
    pub min_size_m: f32,
    /// Closed-form stones that go with each blast (0: none).
    pub small_stones: u32,
    /// Steps the glow is drawn in (0: no glow is drawn).
    pub glow_steps: u32,
    /// Heat of the rocks. `None`, the default, throws cold rock.
    pub glow: Option<BoulderGlow>,
}

impl BoulderSettings {
    /// The cheap level: Low, Deck and mobile.
    pub const CHEAP: Self = Self {
        per_blast: 8,
        max: 24,
        min_size_m: 0.4,
        small_stones: 48,
        glow_steps: 6,
        glow: None,
    };
    /// Medium.
    pub const MEDIUM: Self = Self {
        per_blast: 24,
        max: 96,
        min_size_m: 0.3,
        small_stones: 192,
        glow_steps: 16,
        glow: None,
    };
    /// High, the default.
    pub const HIGH: Self = Self {
        per_blast: 48,
        max: 200,
        min_size_m: 0.3,
        small_stones: 384,
        glow_steps: 32,
        glow: None,
    };
    /// Ultra.
    pub const ULTRA: Self = Self {
        per_blast: 96,
        max: 400,
        min_size_m: 0.3,
        small_stones: 768,
        glow_steps: 64,
        glow: None,
    };

    /// Whether every field is usable.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.max <= MAX_BOULDERS
            && self.min_size_m.is_finite()
            && self.min_size_m >= 0.1
            && self.glow_steps <= 64
            && self.glow.is_none_or(|g| {
                (law::DARK_K..=3_000.0).contains(&g.start_k) && g.hot_share > 0.0 && g.hot_share <= 1.0
            })
    }
}

impl Default for BoulderSettings {
    fn default() -> Self {
        Self::HIGH
    }
}

/// A thrown rock.
#[derive(Component, Debug, Clone, Copy, PartialEq)]
pub struct ThrownBoulder {
    /// Its number, counted from 0 since the plugin was added.
    pub id: u64,
    /// The blast that threw it, counted from 0.
    pub blast: u64,
    /// Longest axis, metres.
    pub size_m: f32,
    /// Shape number ([`law::shape_corners`]).
    pub shape: u8,
    /// The [`Boulders::step`] it left the ground on.
    pub thrown_step: u64,
    /// Its heat at launch.
    pub glow: Option<BoulderGlow>,
}

impl ThrownBoulder {
    /// Temperature on `step` at `fixed_hz`, kelvin; 0 for a cold rock.
    #[must_use]
    pub fn temperature(&self, step: u64, fixed_hz: f64) -> f32 {
        let Some(glow) = self.glow.filter(|_| fixed_hz > 0.0) else {
            return 0.0;
        };
        let age = step.saturating_sub(self.thrown_step) as f64 / fixed_hz;
        law::temperature(glow.start_k, self.size_m, glow.hot_share, age as f32)
    }
}

/// A cone a viewer sees: a rock in one is never removed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoulderView {
    /// Where the viewer is.
    pub eye: Vec3,
    /// Where it looks (any length but 0).
    pub forward: Vec3,
    /// Half of the cone's opening, radians: at least half the picture's diagonal angle.
    pub half_angle: f32,
    /// How far it sees, metres.
    pub far: f32,
}

impl BoulderView {
    /// Whether any part of a sphere may be inside the cone.
    #[must_use]
    pub fn sees(&self, center: Vec3, radius: f32) -> bool {
        let to = center - self.eye;
        let along = to.dot(self.forward.normalize_or(Vec3::NEG_Z));
        if along - radius > self.far {
            return false;
        }
        // At a right angle or wider the cone's side test no longer holds: see everything.
        if to.length() <= radius || self.half_angle >= std::f32::consts::FRAC_PI_2 {
            return true;
        }
        let across = (to.length_squared() - along * along).max(0.0).sqrt();
        let (sin, cos) = det_sin_cos(self.half_angle.max(0.0));
        across * cos - along * sin <= radius
    }
}

/// The viewers rocks must not vanish in front of.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct BoulderViews {
    /// With the `client` feature, replace [`Self::views`] by the scene's cameras every frame
    /// (default). Clear it to fill the views yourself: a server with its players' eyes, a lockstep
    /// game from simulated state.
    pub follow_cameras: bool,
    /// The cones.
    pub views: Vec<BoulderView>,
}

impl Default for BoulderViews {
    fn default() -> Self {
        Self {
            follow_cameras: true,
            views: Vec::new(),
        }
    }
}

/// A ground burst this world played, for the closed-form stones ([`look`]). Sent on replicas too.
#[derive(Message, Debug, Clone, Copy, PartialEq)]
pub struct GroundBurst {
    /// The point on the ground under the charge.
    pub ground: Vec3,
    /// The charge, kg of TNT.
    pub tnt_kg: f32,
    /// The explosion's seed.
    pub seed: u64,
    /// Gravity, m/s².
    pub gravity: f32,
}

/// Counters since the plugin was added.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoulderCounts {
    /// Rocks thrown out of the ground.
    pub thrown: u64,
    /// Rocks a blast wanted but the budget or the cap refused.
    pub refused: u64,
    /// Pushes a later blast gave a rock.
    pub kicked: u64,
    /// Rocks a blast reached but solid geometry shielded.
    pub shielded: u64,
    /// Rocks removed to make room.
    pub removed: u64,
    /// Rocks that fell out of the world.
    pub lost: u64,
    /// Ground bursts this world did not decide, being a replica.
    pub skipped_replica: u64,
}

/// One rock in the book, in the order thrown.
#[derive(Debug, Clone, Copy)]
struct Rock {
    id: u64,
    blast: u64,
    entity: Entity,
    size_m: f32,
    ground_y: f32,
}

/// A blast front on its way to the rocks that existed when the charge went off.
#[derive(Debug, Clone)]
struct Front {
    explosion: Explosion,
    clock: BlastFront,
    step: u64,
    /// Ids still ahead of the front, ascending.
    waiting: Vec<u64>,
}

/// The thrown rocks and the blast fronts running toward them.
#[derive(Resource, Debug, Default)]
pub struct Boulders {
    rocks: Vec<Rock>,
    fronts: Vec<Front>,
    next_id: u64,
    next_blast: u64,
    step: u64,
    counts: BoulderCounts,
}

impl Boulders {
    /// Rocks in the world.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rocks.len()
    }

    /// Whether there is no rock.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rocks.is_empty()
    }

    /// The rocks' entities, oldest first.
    pub fn entities(&self) -> impl Iterator<Item = Entity> + '_ {
        self.rocks.iter().map(|r| r.entity)
    }

    /// Blast fronts still running toward a rock.
    #[must_use]
    pub fn fronts(&self) -> usize {
        self.fronts.len()
    }

    /// Fixed steps since the plugin was added.
    #[must_use]
    pub fn step(&self) -> u64 {
        self.step
    }

    /// The counters.
    #[must_use]
    pub fn counts(&self) -> BoulderCounts {
        self.counts
    }
}

/// Where one rock is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoulderPose {
    /// The rock.
    pub rock: ThrownBoulder,
    /// Its entity.
    pub entity: Entity,
    /// World position.
    pub translation: Vec3,
    /// Orientation.
    pub rotation: Quat,
    /// Speed, m/s.
    pub speed: f32,
    /// Whether it is at rest and costs the solver nothing.
    pub asleep: bool,
}

/// Every rock that has a body, oldest first, as the last step left it.
#[must_use]
pub fn boulder_poses(world: &World) -> Vec<BoulderPose> {
    let (Some(boulders), Some(physics)) = (
        world.get_resource::<Boulders>(),
        world.get_resource::<PhysicsWorld>(),
    ) else {
        return Vec::new();
    };
    boulders
        .rocks
        .iter()
        .filter_map(|r| {
            let rock = *world.get::<ThrownBoulder>(r.entity)?;
            let body = physics.body_snapshot(*world.get::<BodyHandle>(r.entity)?)?;
            Some(BoulderPose {
                rock,
                entity: r.entity,
                translation: body.translation,
                rotation: body.rotation,
                speed: body.linear_velocity.length(),
                asleep: body.sleeping,
            })
        })
        .collect()
}

/// FNV-1a over the number and pose bits of every rock: equal digests mean equal poses.
#[must_use]
pub fn boulder_digest(poses: &[BoulderPose]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |v: u64| {
        for b in v.to_le_bytes() {
            hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    for p in poses {
        eat(p.rock.id);
        for v in p.translation.to_array().into_iter().chain(p.rotation.to_array()) {
            eat(u64::from(v.to_bits()));
        }
    }
    hash
}

/// Adds the thrown rocks. Needs [`super::ExplosionPlugin`] and `regia_physics::PhysicsPlugin`; in
/// no default plugin set.
#[derive(Debug, Clone, Copy, Default)]
pub struct BoulderPlugin;

impl Plugin for BoulderPlugin {
    fn build(&self, app: &mut App) {
        app.add_message::<ExplosionEvent>()
            .add_message::<GroundBurst>()
            .add_message::<OriginShifted>()
            .register_type::<BoulderSettings>()
            .init_resource::<ExplosionSettings>()
            .init_resource::<BoulderSettings>()
            .init_resource::<BoulderViews>()
            .init_resource::<Boulders>()
            .add_systems(
                FixedUpdate,
                (drive_boulders, brake_boulders)
                    .chain()
                    .after(apply_explosions)
                    .before(PhysicsStep),
            )
            .add_systems(
                FixedUpdate,
                shift_boulder_fronts
                    .after(StreamSet::Rebase)
                    .before(StreamSet::Plan),
            );
        #[cfg(feature = "client")]
        look::build(app);
    }
}

/// Moves the running fronts with the floating origin; physics moves the bodies.
fn shift_boulder_fronts(mut shifted: MessageReader<OriginShifted>, mut boulders: ResMut<Boulders>) {
    for message in shifted.read() {
        let shift = Vec3::from_array(message.rebase.shift);
        for front in &mut boulders.fronts {
            front.explosion.center -= shift;
        }
        for rock in &mut boulders.rocks {
            rock.ground_y -= shift.y;
        }
    }
}

/// Air drag on the rocks in flight. A slow or sleeping rock is left alone, so it can come to rest.
fn brake_boulders(
    fixed: Res<FixedTime>,
    boulders: Res<Boulders>,
    rocks: Query<&BodyHandle, With<ThrownBoulder>>,
    mut physics: ResMut<PhysicsWorld>,
) {
    if boulders.is_empty() {
        return;
    }
    let _span = tracing::debug_span!("brake_boulders").entered();
    let dt = fixed.step().as_secs_f32();
    for rock in &boulders.rocks {
        let Ok(handle) = rocks.get(rock.entity).copied() else {
            continue;
        };
        let Some((v, mass)) = physics
            .body_snapshot(handle)
            .filter(|b| !b.sleeping)
            .map(|b| (b.linear_velocity, b.mass))
        else {
            continue;
        };
        if v.length_squared() < DRAG_FLOOR_M_S * DRAG_FLOOR_M_S {
            continue;
        }
        let drag = WindDrag {
            area: law::ROCK_AREA * rock.size_m * rock.size_m,
            cd: law::ROCK_CD,
        };
        let next = drag_velocity(v, Vec3::ZERO, &drag, SEA_LEVEL_AIR_DENSITY, mass, dt);
        physics.set_body_linear_velocity(handle, next, false);
    }
}

/// The bodies of the rocks.
type RockQuery<'w, 's> =
    Query<'w, 's, (&'static BodyHandle, Option<&'static ExternalImpulse>), With<ThrownBoulder>>;

/// Which entities are flying chunks, which are rocks, and any entity's body.
type LookupQueries<'w, 's> = (
    Query<'w, 's, (), With<DestructionChunk>>,
    Query<'w, 's, (), With<ThrownBoulder>>,
    Query<'w, 's, &'static BodyHandle>,
);

/// Runs the blast fronts over the rocks, then throws the rocks of this step's ground bursts (span
/// `drive_boulders`).
#[allow(clippy::too_many_arguments)]
pub fn drive_boulders(
    mut events: MessageReader<ExplosionEvent>,
    mut bursts: MessageWriter<GroundBurst>,
    mut commands: Commands,
    mut boulders: ResMut<Boulders>,
    settings: Res<BoulderSettings>,
    views: Res<BoulderViews>,
    (fixed, gravity): (Res<FixedTime>, Res<Gravity>),
    world: Res<PhysicsWorld>,
    query: PhysicsQuery,
    bodies: RockQuery,
    kinds: KindQuery,
    (debris, alive, handles): LookupQueries,
    (destruction, explosions): (Option<Res<Destruction>>, Res<ExplosionSettings>),
    mut budget: Option<ResMut<DebrisBudget>>,
    level: Option<Res<LevelManager>>,
) {
    let boulders = &mut *boulders;
    boulders.step += 1;
    if boulders.rocks.is_empty() && events.is_empty() {
        return;
    }
    let _span = tracing::debug_span!("drive_boulders").entered();
    let now = boulders.step;
    let place = |entity: Entity| {
        let (handle, _) = bodies.get(entity).ok()?;
        world.body_pose(*handle).map(|(translation, _)| translation)
    };

    // Forget rocks something else removed (a level unload) and drop those out of the world.
    let counts = &mut boulders.counts;
    boulders.rocks.retain(|rock| {
        if !alive.contains(rock.entity) {
            return false;
        }
        let inside = place(rock.entity).is_none_or(|p| p.y > rock.ground_y - LOST_DEPTH_M);
        if !inside {
            commands.entity(rock.entity).despawn();
            counts.lost += 1;
        }
        inside
    });

    push_reached(
        boulders,
        &world,
        &query,
        &bodies,
        &handles,
        &kinds,
        &debris,
        &mut commands,
        fixed.hz,
    );

    let authority = destruction
        .as_ref()
        .map_or(explosions.authority, |d| d.world.authority());
    let g = gravity.0.length();
    for ExplosionEvent(explosion) in events.read() {
        if explosion.validate().is_err() {
            continue;
        }
        let ground = ground_under(&query, &kinds, explosion);
        if let Some(ground) = ground {
            bursts.write(GroundBurst {
                ground,
                tnt_kg: explosion.tnt_kg,
                seed: explosion.seed,
                gravity: g,
            });
        }
        if authority == Authority::Replica {
            boulders.counts.skipped_replica += u64::from(ground.is_some());
            continue;
        }
        if !boulders.rocks.is_empty() {
            boulders.fronts.push(Front {
                explosion: *explosion,
                clock: BlastFront::surface_burst(explosion.tnt_kg),
                step: now,
                waiting: boulders.rocks.iter().map(|r| r.id).collect(),
            });
        }
        let Some(ground) = ground else { continue };
        let blast = boulders.next_blast;
        let mut plan = law::plan(
            explosion.seed,
            explosion.tnt_kg,
            g,
            settings.per_blast,
            settings.min_size_m,
        );
        let wanted = plan.len();
        if wanted == 0 {
            continue;
        }
        boulders.next_blast += 1;
        if let Some(budget) = budget.as_deref_mut() {
            plan.truncate(budget.push(BUDGET_ID | blast, wanted as u32) as usize);
        }
        let room = make_room(
            boulders,
            plan.len(),
            &settings,
            &views,
            ground,
            &place,
            &mut commands,
        );
        plan.truncate(room);
        boulders.counts.refused += (wanted - plan.len()) as u64;
        for rock in &plan {
            let id = boulders.next_id;
            boulders.next_id += 1;
            let at = surface_at(&query, &kinds, ground, rock) + Vec3::Y * rock.offset.y;
            let mut entity = commands.spawn((
                Transform {
                    translation: at,
                    rotation: rock.rotation,
                    // The drawn mesh is one metre long; colliders do not read the scale.
                    scale: Vec3::splat(rock.size_m),
                },
                ThrownBoulder {
                    id,
                    blast,
                    size_m: rock.size_m,
                    shape: rock.shape,
                    thrown_step: now,
                    glow: settings.glow,
                },
                RigidBody {
                    ccd: true,
                    angular_damping: ROLL_DAMPING,
                    ..RigidBody::default()
                },
                Collider {
                    shape: ColliderShape::ConvexHull {
                        points: law::shape_corners(rock.shape)
                            .iter()
                            .map(|c| *c * rock.size_m)
                            .collect(),
                    },
                    density: law::ROCK_DENSITY,
                    friction: FRICTION,
                    restitution: RESTITUTION,
                    restitution_combine: CombineRule::Max,
                    ..Collider::default()
                },
                Velocity {
                    linear: rock.velocity,
                    angular: rock.spin,
                },
            ));
            if let Some(level) = level.as_ref().and_then(|l| l.current()) {
                entity.insert(LevelMember::from_level(level));
            }
            boulders.rocks.push(Rock {
                id,
                blast,
                entity: entity.id(),
                size_m: rock.size_m,
                ground_y: ground.y,
            });
            boulders.counts.thrown += 1;
        }
    }
}

/// Pushes every rock a front has reached by this step, in the order the blasts went off and then
/// the order the rocks were thrown.
#[allow(clippy::too_many_arguments)]
fn push_reached(
    boulders: &mut Boulders,
    world: &PhysicsWorld,
    query: &PhysicsQuery,
    bodies: &RockQuery,
    handles: &Query<&BodyHandle>,
    kinds: &KindQuery,
    debris: &Query<(), With<DestructionChunk>>,
    commands: &mut Commands,
    fixed_hz: f64,
) {
    if boulders.fronts.is_empty() {
        return;
    }
    let Boulders {
        rocks,
        fronts,
        counts,
        step,
        ..
    } = boulders;
    let mut pushes: BTreeMap<u64, (Entity, ExternalImpulse)> = BTreeMap::new();
    let (mut source, mut skip) = (Vec::new(), Vec::new());
    for front in fronts.iter_mut() {
        let explosion = front.explosion;
        let elapsed = (*step - front.step) as f64 / fixed_hz;
        // What blew up shields nothing, nor do its child colliders.
        source.clear();
        if let Some(ignored) = explosion.ignore {
            match handles.get(ignored) {
                Ok(handle) => own_entities(world, ignored, *handle, &[], &mut source),
                Err(_) => source.push(ignored),
            }
        }
        front.waiting.retain(|id| {
            let Ok(index) = rocks.binary_search_by_key(id, |r| r.id) else {
                return false;
            };
            let entity = rocks[index].entity;
            if explosion.ignore == Some(entity) {
                return false;
            }
            // A rock thrown a step ago may not have its body yet: it stays ahead of the front.
            let Ok((handle, before)) = bodies.get(entity) else {
                return true;
            };
            let Some(body) = body_facts(world, *handle) else {
                return true;
            };
            let distance = (body.com - explosion.center).length();
            if !front.clock.reached(elapsed, f64::from(distance)) {
                return true;
            }
            let gain = explosion.falloff.gain(distance, explosion.radius);
            if gain <= 0.0 {
                return false;
            }
            if explosion.occlusion == Occlusion::RayCast && distance > OCCLUSION_MARGIN {
                own_entities(world, entity, *handle, &source, &mut skip);
                if shielded(query, world, kinds, debris, &explosion, &skip, body.com) {
                    counts.shielded += 1;
                    return false;
                }
            }
            if let Some((linear, torque)) = push_of(&explosion, &body, gain) {
                let slot = pushes
                    .entry(*id)
                    .or_insert_with(|| (entity, before.cloned().unwrap_or_default()));
                slot.1.impulse += linear;
                slot.1.torque_impulse += torque;
                counts.kicked += 1;
            }
            false
        });
    }
    // Past the radius the push is zero: whatever still waits there gets nothing.
    fronts.retain(|f| {
        !f.waiting.is_empty()
            && !f.clock.reached(
                (*step - f.step) as f64 / fixed_hz,
                f64::from(f.explosion.radius) + 1.0,
            )
    });
    for (entity, impulse) in pushes.into_values() {
        commands.entity(entity).insert(impulse);
    }
}

/// Whether solid geometry shields a rock from the blast. A charge lies on the ground and so do
/// the rocks, where any bump would cut the straight line between them; the fireball stands taller,
/// so its top (one crater radius up, when nothing covers the charge) counts as well.
fn shielded(
    query: &PhysicsQuery,
    world: &PhysicsWorld,
    kinds: &KindQuery,
    debris: &Query<(), With<DestructionChunk>>,
    explosion: &Explosion,
    skip: &[Entity],
    com: Vec3,
) -> bool {
    let blocked = |from: &Explosion, to: Vec3| occluded(query, world, kinds, debris, from, skip, to);
    if !blocked(explosion, com) {
        return false;
    }
    let top = Explosion {
        center: explosion.center + Vec3::Y * law::crater_radius(explosion.tnt_kg),
        ..*explosion
    };
    // The way up is cast downward and ends above the charge, which may touch the ground.
    let above = explosion.center + Vec3::Y * charge_lift(explosion);
    top.center == explosion.center || blocked(&top, above) || blocked(&top, com)
}

/// Solid ground a ray may stop at: static bodies and bare static colliders.
fn cast_down(query: &PhysicsQuery, kinds: &KindQuery, from: Vec3, depth: f32) -> Option<Vec3> {
    let fixed = |e: Entity| {
        kinds
            .get(e)
            .is_ok_and(|(body, _)| body.is_none_or(|b| b.kind == regia_physics::BodyKind::Static))
    };
    let filter = QueryFilter::new().exclude_sensors().predicate(&fixed);
    query
        .raycast(from, Vec3::NEG_Y, depth, filter)
        .map(|hit| hit.point)
}

/// How far above the charge a ray starts, metres: a charge on the ground may sit exactly on the
/// surface or just in it.
fn charge_lift(explosion: &Explosion) -> f32 {
    (0.1 * law::crater_radius(explosion.tnt_kg)).min(0.5)
}

/// The ground under the charge, when it is close enough (one crater radius) to be thrown.
fn ground_under(query: &PhysicsQuery, kinds: &KindQuery, explosion: &Explosion) -> Option<Vec3> {
    let reach = law::crater_radius(explosion.tnt_kg);
    if reach <= 0.0 {
        return None;
    }
    let up = charge_lift(explosion);
    cast_down(query, kinds, explosion.center + Vec3::Y * up, reach + up)
}

/// The ground where a rock leaves: the surface at its place, or the level of the burst where there
/// is none within its distance from the centre.
fn surface_at(query: &PhysicsQuery, kinds: &KindQuery, ground: Vec3, rock: &law::RockLaunch) -> Vec3 {
    let out = Vec3::new(rock.offset.x, 0.0, rock.offset.z);
    let reach = out.length() + rock.size_m;
    cast_down(query, kinds, ground + out + Vec3::Y * reach, 2.0 * reach).unwrap_or(ground + out)
}

/// Removes rocks so that `wanted` new ones fit under the cap, and answers how many do: the oldest
/// blast's first, the farthest of a blast first, none that a viewer may see.
fn make_room(
    boulders: &mut Boulders,
    wanted: usize,
    settings: &BoulderSettings,
    views: &BoulderViews,
    ground: Vec3,
    place: &dyn Fn(Entity) -> Option<Vec3>,
    commands: &mut Commands,
) -> usize {
    let max = settings.max.min(MAX_BOULDERS) as usize;
    let excess = (boulders.rocks.len() + wanted).saturating_sub(max);
    if excess == 0 {
        return wanted;
    }
    let far = |p: Vec3| {
        views
            .views
            .iter()
            .map(|v| v.eye.distance_squared(p))
            .reduce(f32::min)
            .unwrap_or_else(|| ground.distance_squared(p))
    };
    // Rocks thrown on this very step have no place yet and are not candidates.
    let mut candidates: Vec<(u64, f32, u64, Entity)> = boulders
        .rocks
        .iter()
        .filter_map(|r| Some((r, place(r.entity)?)))
        .filter(|(r, p)| !views.views.iter().any(|v| v.sees(*p, r.size_m)))
        .map(|(r, p)| (r.blast, far(p), r.id, r.entity))
        .collect();
    candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.total_cmp(&a.1)).then(a.2.cmp(&b.2)));
    candidates.truncate(excess);
    for (.., entity) in &candidates {
        commands.entity(*entity).despawn();
    }
    boulders.counts.removed += candidates.len() as u64;
    let mut gone: Vec<u64> = candidates.iter().map(|c| c.2).collect();
    gone.sort_unstable();
    boulders.rocks.retain(|r| gone.binary_search(&r.id).is_err());
    max.saturating_sub(boulders.rocks.len()).min(wanted)
}
