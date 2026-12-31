// SPDX-License-Identifier: MIT-0
//! The game side of a tick: driving, targeting, firing, sounds and effects.
//!
//! Every system walks [`Army`] in index order and every random choice comes from
//! [`mix`], so a run depends only on its settings.

use std::ops::ControlFlow;
use std::sync::OnceLock;

use regia_app::prelude::*;
use regia_audio::{Audio, AudioEmitter, ListenerFrame, PlaybackParams, SoundAsset, SoundClip};
use regia_core::math::det::{quat_mul, quat_rotate};
use regia_core::math::{Quat, Vec3};
use regia_core::tasks::TaskPool;
use regia_detsim::broadphase::{BroadBody, BroadphaseConfig, FloorRule};
use regia_detsim::math;
use regia_detsim::par::ChunkWorkers;
use regia_detsim::spatial::{DetSpatial, SpatialRow};
use regia_net::replication::NetVelocity;
use regia_physics::{BatchOptions, CollisionLayer, PhysicsPose, PhysicsQuery, QueryFilter, Velocity};
use regia_scene::Transform;
use regia_vfx::SpawnEffect;

use crate::config::{ArmyConfig, Workers};
use crate::order::Digests;
use crate::queries::{QuerySnapshot, TargetQueryBatch};
use crate::scene::{
    Army, ArmyConfigRes, Battlefield, UNIT_HP, UNIT_LAYER, Unit, UnitNet, UnitParts, WORLD_LAYER,
    battle_point, groups, mix, pitch, yaw,
};

/// Enemies are looked for within this distance.
pub const TARGET_RANGE: f32 = 300.0;
/// Half of the 60 degree lock-on cone, in radians.
pub const LOCK_HALF_ANGLE: f32 = std::f32::consts::FRAC_PI_6;
/// Health one hit takes.
const HIT_DAMAGE: u32 = 10;
/// A unit this close to its waypoint takes the next one (when no Lua mod gives orders).
const WAYPOINT_REACHED: f32 = 12.0;
/// Height of the muzzle over the unit's center.
pub(crate) const MUZZLE_HEIGHT: f32 = 1.4;
/// Contract shape: shot speed in m/s.
pub const SHOT_SPEED: f32 = 90.0;
/// Contract shape: ticks a shot flies before it expires (enough for the targeting range).
pub const SHOT_LIFE: u32 = 250;
/// Contract shape: radius of a shot's swept capsule in metres.
pub const SHOT_RADIUS: f32 = 0.3;
/// Contract shape: radius of a unit for the swept-shot test (the targeting grid's radius).
pub const UNIT_RADIUS: f32 = 2.0;
/// Contract shape: ticks a destroyed unit stays down before it returns at full health.
pub const DOWN_TICKS: u32 = 60;
/// Contract shape: terrain height probes per tick at 200 and 400 craft (the script query mix);
/// other craft counts follow [`crate::config::contract_rate`].
pub const TERRAIN_PROBES: (f32, f32) = (38.723, 69.2);

/// What happened so far, for the report.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    /// Ticks run.
    pub ticks: u64,
    /// Enemies found by the nearest-enemy query, over all ticks.
    pub nearest_hits: u64,
    /// Enemies seen in lock-on cones, over all ticks.
    pub cone_hits: u64,
    /// Line-of-fire casts.
    pub rays: u64,
    /// Line-of-fire casts that ground or a prop stopped.
    pub blocked: u64,
    /// Shots fired.
    pub shots: u64,
    /// Units brought to zero health.
    pub kills: u64,
    /// Orders taken from Lua mods.
    pub orders: u64,
}

/// One shot fired this tick: where the muzzle sound starts.
#[derive(Debug, Clone, Copy)]
struct Shot {
    from: Vec3,
}

/// Where a shot hit something this tick.
#[derive(Debug, Clone, Copy)]
struct Impact {
    at: Vec3,
    seed: u64,
}

/// A shot in flight (contract shape).
#[derive(Debug, Clone, Copy)]
struct Flying {
    at: Vec3,
    velocity: Vec3,
    life: u32,
    group: u8,
    seed: u64,
}

/// What one tick did: the window census of the contract.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TickCensus {
    /// Units in the battle (not down), craft and defenders.
    pub live: u32,
    /// Moving craft in the battle.
    pub live_craft: u32,
    /// Shots in flight after the tick.
    pub in_flight: u32,
    /// Shots fired this tick.
    pub fired: u32,
    /// Shots that hit a unit, the ground or a prop this tick (every shot outside the contract
    /// shape).
    pub impacts: u32,
    /// Spatial grid queries: nearest, sector and swept segment.
    pub queries: u64,
    /// Candidates the grid handed to the exact tests.
    pub candidates: u64,
    /// Physics ray casts: lines of fire and swept shots against the world.
    pub rays: u32,
    /// Terrain height probes.
    pub terrain_probes: u32,
    /// Queries the Lua scripts reported.
    pub script_queries: u32,
}

/// The targeting scratch memory, kept between ticks.
#[derive(Resource)]
pub struct Targeting {
    spatial: DetSpatial,
    queries: TargetQueryBatch,
    /// Threads for the cone and line-of-fire batches, `ArmyConfig::query_workers` of them, or
    /// `None` to run the batches on the targeting thread. They are kept apart from the compute
    /// pool because a batch waits for its helper tasks by running tasks from its own pool: on the
    /// shared pool that can be another system's whole task, which then lands in the targeting
    /// time.
    query_pool: OnceLock<Option<TaskPool>>,
    /// Position of each unit, in army order. Stays at the last known place until a body exists.
    positions: Vec<Vec3>,
    /// Packed XZ coordinates matching `positions`, for cache-dense spatial distance checks.
    pos_xz: Vec<[f32; 2]>,
    /// Horizontal forward direction of each unit.
    forward: Vec<[f32; 2]>,
    nearest: Vec<Option<usize>>,
    prev_nearest: Vec<Option<usize>>,
    locked: Vec<Option<usize>>,
    clear: Vec<bool>,
    shots: Vec<Shot>,
    impacts: Vec<Impact>,
    flying: Vec<Flying>,
    /// Group of each unit, in army order.
    group: Vec<u8>,
    /// Whether each unit is in the battle (not down).
    alive: Vec<bool>,
}

impl Default for Targeting {
    fn default() -> Self {
        Self {
            spatial: DetSpatial::new(BroadphaseConfig {
                cell_size: 40.0,
                margin: 0.5,
                max_cells: 1 << 16,
                // Height never hides an enemy: the line-of-fire cast decides that.
                floor_rule: FloorRule::Never,
                world_bounds: None,
                large_radius: None,
            }),
            queries: TargetQueryBatch::default(),
            query_pool: OnceLock::new(),
            positions: Vec::new(),
            pos_xz: Vec::new(),
            forward: Vec::new(),
            nearest: Vec::new(),
            prev_nearest: Vec::new(),
            locked: Vec::new(),
            clear: Vec::new(),
            shots: Vec::new(),
            impacts: Vec::new(),
            flying: Vec::new(),
            group: Vec::new(),
            alive: Vec::new(),
        }
    }
}

/// The two sounds of the battle.
#[derive(Resource)]
pub struct ArmySounds {
    weapon: SoundAsset,
    engine: SoundAsset,
}

impl ArmySounds {
    /// Synthesizes a 0.4 s weapon crack and a 1 s engine hum.
    ///
    /// # Errors
    /// The message of the clip's own check.
    pub fn new() -> Result<Self, String> {
        const RATE: u32 = 48_000;
        let clip = |seconds: f32, wave: &dyn Fn(u32, f32) -> f32| -> Result<SoundAsset, String> {
            let frames = (seconds * RATE as f32) as u32;
            let samples: Vec<f32> = (0..frames).map(|i| wave(i, i as f32 / RATE as f32)).collect();
            SoundClip::new(samples, RATE)
                .map(|clip| SoundAsset::from_clip(&clip))
                .map_err(|e| e.to_string())
        };
        let noise = |i: u32| (mix(3, u64::from(i), 0) >> 40) as f32 / (1u32 << 23) as f32 - 1.0;
        Ok(Self {
            weapon: clip(0.4, &|i, t| noise(i) * (-12.0 * t).exp() * 0.6)?,
            engine: clip(1.0, &|_, t| {
                let hum = (t * 70.0 * std::f32::consts::TAU).sin()
                    + 0.5 * (t * 141.0 * std::f32::consts::TAU).sin();
                hum * (t * std::f32::consts::PI).sin() * 0.2
            })?,
        })
    }
}

/// Selects the worker pool for deterministic targeting and flight-ray batches: an explicit
/// `--query-workers > 1` uses its own pool, `--workers det` / `det:N` (`N != 1`) reuses the
/// shared compute pool, and all other modes stay serial.
fn targeting_workers<'a>(
    config: &ArmyConfig,
    query_pool: &'a OnceLock<Option<TaskPool>>,
) -> ChunkWorkers<'a> {
    if config.query_workers > 1 {
        return query_pool
            .get_or_init(|| {
                Some(regia_core::tasks::dedicated_pool(
                    config.query_workers,
                    "army-query",
                ))
            })
            .as_ref()
            .map_or(ChunkWorkers::Serial, ChunkWorkers::Pool);
    }
    if matches!(config.workers, Workers::Deterministic(n) if n != 1) {
        ChunkWorkers::Compute
    } else {
        ChunkWorkers::Serial
    }
}

/// The smallest turn from `from` to `to`, in radians.
fn turn(from: f32, to: f32) -> f32 {
    use std::f32::consts::{PI, TAU};
    (to - from + PI).rem_euclid(TAU) - PI
}

/// Drives every unit toward its waypoint by setting its body's velocity.
pub fn steer(
    config: Res<ArmyConfigRes>,
    army: Res<Army>,
    mut units: Query<(&mut Unit, &PhysicsPose, &mut Velocity)>,
) {
    let _span = tracing::debug_span!("army_steer").entered();
    let own_patrol = config.0.lua_vms == 0;
    for &entity in &army.0 {
        let Ok((mut unit, pose, mut velocity)) = units.get_mut(entity) else {
            continue;
        };
        if unit.down > 0 {
            // A wreck until it returns.
            velocity.linear.x *= 0.8;
            velocity.linear.z *= 0.8;
            velocity.angular.y = 0.0;
            continue;
        }
        let to = unit.waypoint - pose.translation;
        if own_patrol && math::hypot(to.x, to.z) < WAYPOINT_REACHED {
            unit.leg += 1;
            unit.waypoint = battle_point(config.0.seed, 100 + unit.index as u64, u64::from(unit.leg));
        }
        // `quat_rotate`, not glam's `*`: the operator fuses multiply-adds on aarch64 only.
        let forward = quat_rotate(pose.rotation, Vec3::Z);
        let up = quat_rotate(pose.rotation, Vec3::Y);
        let error = turn(math::atan2(forward.x, forward.z), math::atan2(to.x, to.z));
        if up.y < 0.4 {
            // Tipped over: roll back upright instead of driving.
            velocity.angular = up.cross(Vec3::Y) * 4.0;
            continue;
        }
        velocity.angular.y = (error * 2.0).clamp(-1.5, 1.5);
        let speed = unit.speed * math::cos(error).max(0.2);
        let target = Vec3::new(forward.x, 0.0, forward.z).normalize_or_zero() * speed;
        // A partial step per tick leaves collisions a say in the motion.
        velocity.linear.x += (target.x - velocity.linear.x) * 0.2;
        velocity.linear.z += (target.z - velocity.linear.z) * 0.2;
    }
}

/// Turns turrets to their targets, pumps barrels and spins wheels: 6 local transforms per unit.
pub fn animate_parts(
    army: Res<Army>,
    units: Query<(&Unit, &UnitParts, &PhysicsPose)>,
    mut transforms: Query<&mut Transform, Without<Unit>>,
) {
    let _span = tracing::debug_span!("army_animate_parts").entered();
    const TICK: f32 = 1.0 / 60.0;
    for &entity in &army.0 {
        let Ok((unit, parts, pose)) = units.get(entity) else {
            continue;
        };
        let forward = quat_rotate(pose.rotation, Vec3::Z);
        if let Ok(mut turret) = transforms.get_mut(parts.turret) {
            turret.rotation = yaw(unit.aim - math::atan2(forward.x, forward.z));
        }
        if let Ok(mut barrel) = transforms.get_mut(parts.barrel) {
            barrel.translation.z = 1.3 - 0.4 * (unit.cooldown as f32 / 150.0);
        }
        for wheel in parts.wheels {
            if let Ok(mut wheel) = transforms.get_mut(wheel) {
                wheel.rotation = quat_mul(wheel.rotation, pitch(unit.speed * TICK / 0.5));
            }
        }
    }
}

/// The three queries of every unit: nearest enemy in range, enemies in the lock-on cone, and the
/// line of fire to the chosen target.
#[allow(clippy::too_many_arguments)]
pub fn target(
    config: Res<ArmyConfigRes>,
    army: Res<Army>,
    field: Res<Battlefield>,
    mut units: Query<(&mut Unit, Option<&PhysicsPose>, &Transform)>,
    physics: PhysicsQuery,
    mut targeting: ResMut<Targeting>,
    mut counters: ResMut<Counters>,
    mut census: ResMut<TickCensus>,
    digests: Option<ResMut<Digests>>,
) {
    let _span = tracing::debug_span!("army_ai").entered();
    let all_groups = (1u64 << groups(&config.0)) - 1;
    let Targeting {
        spatial,
        queries,
        query_pool,
        positions,
        pos_xz,
        forward,
        nearest,
        prev_nearest,
        locked,
        clear,
        group,
        alive,
        ..
    } = &mut *targeting;
    let count = army.0.len();
    counters.ticks += 1;
    *census = TickCensus {
        script_queries: census.script_queries,
        ..TickCensus::default()
    };
    let before = spatial.stats();
    {
        let _span = tracing::debug_span!("army_ai_spatial_build").entered();
        positions.clear();
        pos_xz.clear();
        forward.clear();
        group.clear();
        alive.clear();
        for &entity in &army.0 {
            let unit = units.get(entity).ok();
            // Static defenders may have no physics pose; their transform never moves.
            let (at, rotation) = unit.map_or((Vec3::ZERO, Quat::IDENTITY), |(_, pose, transform)| {
                pose.map_or((transform.translation, transform.rotation), |p| {
                    (p.translation, p.rotation)
                })
            });
            let ahead = quat_rotate(rotation, Vec3::Z);
            positions.push(at);
            pos_xz.push([at.x, at.z]);
            let length = math::hypot(ahead.x, ahead.z).max(1e-6);
            forward.push([ahead.x / length, ahead.z / length]);
            group.push(unit.map_or(0, |(u, ..)| u.group));
            let up = unit.is_some_and(|(u, ..)| u.down == 0);
            alive.push(up);
            census.live += u32::from(up);
            census.live_craft += u32::from(up && unit.is_some_and(|(u, ..)| !u.stationary));
        }
        let built = spatial.build_from(positions, |index, at| SpatialRow {
            slot: index,
            body: body(*at),
            // A unit that is down matches no query.
            group_mask: if alive[index] { 1 << group[index] } else { 0 },
            flags: 0,
        });
        if let Err(error) = built {
            tracing::error!("targeting grid: {error}");
            return;
        }
    }
    let workers = targeting_workers(&config.0, query_pool);
    let snapshot = QuerySnapshot {
        positions,
        pos_xz,
        forward,
        group,
        alive,
        all_groups,
    };
    {
        let _span = tracing::debug_span!("army_ai_nearest").entered();
        std::mem::swap(prev_nearest, nearest);
        counters.nearest_hits +=
            queries.nearest_with_hints(spatial, snapshot, prev_nearest, nearest, workers);
    }
    let query_batch_span = tracing::debug_span!("army_ai_query_batch", queries = count).entered();
    {
        let _span = tracing::debug_span!("army_ai_cone").entered();
        counters.cone_hits += queries.cones(spatial, snapshot, locked, workers);
    }
    let after = spatial.stats();
    census.queries = (after.queries + after.shape_queries) - (before.queries + before.shape_queries);
    census.candidates = after.candidates - before.candidates;
    if let Some(mut digests) = digests {
        let reference = |index: usize| {
            // The serial reference: every enemy in range, lowest (distance, index) first. The
            // grid's metric is the same squared flat distance, so ties go to the lower index too.
            let at = positions[index];
            let mask = enemy_mask(all_groups, group[index]);
            (0..count)
                .filter(|&other| alive[other] && alive[index] && mask & (1 << group[other]) != 0)
                .map(|other| (flat_squared(at, positions[other]), other))
                .filter(|&(d, _)| d <= TARGET_RANGE * TARGET_RANGE)
                .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
                .map(|(_, other)| other)
        };
        for (index, found) in nearest.iter().enumerate().take(count) {
            if reference(index) != *found {
                digests.spatial_reference_mismatches += 1;
            }
        }
        for (found, lock) in nearest.iter().zip(locked.iter()).take(count) {
            digests.spatial.add(found.map_or(u64::MAX, |o| o as u64));
            digests.spatial.add(lock.map_or(u64::MAX, |o| o as u64));
        }
    }
    {
        let _span = tracing::debug_span!("army_ai_line_of_fire").entered();
        let selected = queries.queue_lines(positions, locked, nearest);
        let options = BatchOptions::new()
            .from_layer(CollisionLayer::new(UNIT_LAYER))
            .layers(1 << WORLD_LAYER);
        queries.lines_occluded(count, clear, workers, |rays, executor, output| {
            physics.raycast_any_batch_ordered(rays, &options, executor, output);
        });
        counters.rays += selected;
        counters.blocked += selected - clear.iter().filter(|&&free| free).count() as u64;
        census.rays += selected as u32;
    }
    drop(query_batch_span);
    if config.0.contract {
        // The script query mix's terrain height probes, spread over the units in turn.
        let _span = tracing::debug_span!("army_ai_terrain").entered();
        let probes =
            crate::config::contract_rate(config.0.units, TERRAIN_PROBES.0, TERRAIN_PROBES.1).round() as usize;
        let mut sum = 0.0_f32;
        for k in 0..probes {
            let at = positions[(counters.ticks as usize * probes + k) % count.max(1)];
            sum += field.0.sample_bilinear(at.x, at.z);
        }
        std::hint::black_box(sum);
        census.terrain_probes = probes as u32;
    }
    for (index, &entity) in army.0.iter().enumerate() {
        if let (Some(other), Ok((mut unit, ..))) = (locked[index].or(nearest[index]), units.get_mut(entity)) {
            let to = positions[other] - positions[index];
            let error = turn(unit.aim, math::atan2(to.x, to.z));
            unit.aim = turn(0.0, unit.aim + error.clamp(-0.05, 0.05));
        }
    }
}

/// Fires every ready weapon that has a lock and a clear line, and applies the hits.
///
/// Outside the contract shape a shot hits its target the tick it is fired and a destroyed unit
/// returns at once. In the contract shape a shot flies ([`SHOT_SPEED`]) and is swept against the
/// enemy units and the world each tick, and a destroyed unit stays down for [`DOWN_TICKS`].
#[allow(clippy::too_many_arguments)]
pub fn fire(
    config: Res<ArmyConfigRes>,
    army: Res<Army>,
    field: Res<Battlefield>,
    mut units: Query<&mut Unit>,
    physics: PhysicsQuery,
    mut targeting: ResMut<Targeting>,
    mut counters: ResMut<Counters>,
    mut census: ResMut<TickCensus>,
) {
    let _span = tracing::debug_span!("army_fire").entered();
    let contract = config.0.contract;
    let all_groups = (1u64 << groups(&config.0)) - 1;
    let Targeting {
        spatial,
        queries,
        query_pool,
        positions,
        locked,
        clear,
        shots,
        impacts,
        flying,
        group,
        alive,
        ..
    } = &mut *targeting;
    shots.clear();
    impacts.clear();
    for (index, &entity) in army.0.iter().enumerate() {
        let Ok(mut unit) = units.get_mut(entity) else {
            continue;
        };
        if unit.down > 0 {
            unit.down -= 1;
            if unit.down == 0 {
                unit.hp = UNIT_HP;
            }
            continue;
        }
        unit.cooldown = unit.cooldown.saturating_sub(1);
        let (Some(&Some(other)), Some(true)) = (locked.get(index), clear.get(index)) else {
            continue;
        };
        if unit.cooldown > 0 {
            continue;
        }
        let seed = mix(config.0.seed, 1000 + index as u64, counters.ticks);
        unit.cooldown = 90 + (seed % 60) as u32;
        counters.shots += 1;
        let from = positions[index] + Vec3::Y * MUZZLE_HEIGHT;
        shots.push(Shot { from });
        if contract {
            let aim = positions[other] + Vec3::Y * 0.5 - from;
            let velocity = aim.normalize_or(Vec3::Z) * SHOT_SPEED;
            flying.push(Flying {
                at: from,
                velocity,
                life: SHOT_LIFE,
                group: group[index],
                seed,
            });
            continue;
        }
        impacts.push(Impact {
            at: positions[other],
            seed,
        });
        if let Some(Ok(mut hit)) = army.0.get(other).map(|&e| units.get_mut(e)) {
            hit.hp = hit.hp.saturating_sub(HIT_DAMAGE);
            if hit.hp == 0 {
                hit.hp = UNIT_HP;
                counters.kills += 1;
            }
        }
    }
    census.fired = shots.len() as u32;
    if contract {
        let _span = tracing::debug_span!("army_fire_flight").entered();
        let before = spatial.stats();
        let step = 1.0 / 60.0;
        let filter = || {
            QueryFilter::new()
                .from_layer(CollisionLayer::new(UNIT_LAYER))
                .layers(1 << WORLD_LAYER)
        };
        let workers = targeting_workers(&config.0, query_pool);
        let batch_walls = (!matches!(workers, ChunkWorkers::Serial) && flying.len() >= 16).then(|| {
            let options = BatchOptions::new()
                .from_layer(CollisionLayer::new(UNIT_LAYER))
                .layers(1 << WORLD_LAYER);
            queries.flight_lines(
                flying.iter().map(|shot| (shot.at, shot.velocity * step)),
                workers,
                |rays, executor, output| {
                    physics.raycast_batch_ordered(rays, &options, executor, output);
                },
            )
        });
        let mut kept = 0;
        for k in 0..flying.len() {
            let shot = flying[k];
            let travel = shot.velocity * step;
            let end = shot.at + travel;
            // The exact test: the lowest (t, slot) whose disc the swept capsule touches inside
            // the unit's height band. Candidates come in ascending slot order, so the strict `<`
            // keeps the lowest slot on equal `t`.
            let mut best: Option<(f32, usize)> = None;
            let _ = spatial.along_segment(
                body(shot.at),
                [end.x, end.z],
                SHOT_RADIUS,
                enemy_mask(all_groups, shot.group),
                |slot| {
                    if alive[slot]
                        && let Some(t) = sweep(shot.at, travel, positions[slot])
                        && best.is_none_or(|(b, _)| t < b)
                    {
                        best = Some((t, slot));
                    }
                    ControlFlow::Continue(())
                },
            );
            let length = travel.length();
            census.rays += 1;
            let wall = if let Some(hits) = batch_walls {
                hits[k].map(|hit| hit.distance / length.max(1e-6))
            } else {
                physics
                    .raycast(shot.at, travel / length.max(1e-6), length, filter())
                    .map(|hit| hit.distance / length.max(1e-6))
            };
            let ground = field.0.sample_bilinear(end.x, end.z) >= end.y;
            match (best, wall) {
                (Some((t, slot)), wall) if wall.is_none_or(|w| t <= w) => {
                    impacts.push(Impact {
                        at: shot.at + travel * t,
                        seed: shot.seed,
                    });
                    if let Some(Ok(mut hit)) = army.0.get(slot).map(|&e| units.get_mut(e)) {
                        hit.hp = hit.hp.saturating_sub(HIT_DAMAGE);
                        if hit.hp == 0 {
                            hit.down = DOWN_TICKS;
                            hit.cooldown = 0;
                            alive[slot] = false;
                            counters.kills += 1;
                        }
                    }
                }
                (_, Some(w)) => impacts.push(Impact {
                    at: shot.at + travel * w,
                    seed: shot.seed,
                }),
                _ if ground => impacts.push(Impact {
                    at: end,
                    seed: shot.seed,
                }),
                _ if shot.life > 1 => {
                    flying[kept] = Flying {
                        at: end,
                        life: shot.life - 1,
                        ..shot
                    };
                    kept += 1;
                }
                _ => {}
            }
        }
        flying.truncate(kept);
        let after = spatial.stats();
        census.queries += after.segment_queries - before.segment_queries;
        census.candidates += after.candidates - before.candidates;
    }
    census.impacts = impacts.len() as u32;
    census.in_flight = flying.len() as u32;
}

/// Where along `travel` (as a fraction) a shot from `from` first comes within the hit radius of
/// a unit at `center`, inside the unit's height band.
fn sweep(from: Vec3, travel: Vec3, center: Vec3) -> Option<f32> {
    let reach = UNIT_RADIUS + SHOT_RADIUS;
    let (dx, dz) = (travel.x, travel.z);
    let (px, pz) = (from.x - center.x, from.z - center.z);
    let a = dx * dx + dz * dz;
    let b = 2.0 * (px * dx + pz * dz);
    let c = px * px + pz * pz - reach * reach;
    let t = if c <= 0.0 {
        0.0
    } else {
        let disc = b * b - 4.0 * a * c;
        if a <= 0.0 || disc < 0.0 {
            return None;
        }
        (-b - math::sqrt(disc)) / (2.0 * a)
    };
    if !(0.0..=1.0).contains(&t) {
        return None;
    }
    let y = from.y + travel.y * t;
    (y >= center.y - 1.5 && y <= center.y + 2.5).then_some(t)
}

/// Plays a weapon sound per shot and a one-second engine sound per unit about every 1.5 s.
pub fn sounds(
    army: Res<Army>,
    sounds: Res<ArmySounds>,
    targeting: Res<Targeting>,
    counters: Res<Counters>,
    mut audio: ResMut<Audio>,
) {
    const ENGINE_PERIOD: u64 = 90;
    let _span = tracing::debug_span!("army_sounds").entered();
    let emitter = AudioEmitter {
        min_distance: 10.0,
        max_distance: 400.0,
        ..AudioEmitter::default()
    };
    audio.set_listener(ListenerFrame::looking_at(Vec3::new(0.0, 20.0, 0.0), Vec3::NEG_Z));
    let mut play = |sound: &SoundAsset, volume_db: f32, at: Vec3| {
        let params = PlaybackParams {
            volume_db,
            ..PlaybackParams::default()
        };
        if let Err(error) = audio.play_asset_at(sound, params, at, &emitter) {
            tracing::debug!("sound not queued: {error}");
        }
    };
    for shot in &targeting.shots {
        play(&sounds.weapon, 0.0, shot.from);
    }
    for index in 0..army.0.len() {
        // The stagger spreads the engines evenly over the period.
        if (counters.ticks + index as u64 * 37).is_multiple_of(ENGINE_PERIOD)
            && let Some(&at) = targeting.positions.get(index)
        {
            play(&sounds.engine, -12.0, at);
        }
    }
}

/// Requests a blast and an expanding ground ring per impact.
pub fn effects(field: Res<Battlefield>, targeting: Res<Targeting>, mut spawn: MessageWriter<SpawnEffect>) {
    let _span = tracing::debug_span!("army_effects").entered();
    for impact in &targeting.impacts {
        for (effect, above) in [("army_blast", 0.8), ("army_ring", 0.15)] {
            spawn.write(SpawnEffect {
                effect: effect.to_owned(),
                position: field.on_ground(impact.at, above),
                forward: Vec3::Y,
                seed: Some(impact.seed),
            });
        }
    }
}

/// Copies the battle state into the replicated components.
pub fn publish(army: Res<Army>, mut units: Query<(&Unit, &Velocity, &mut NetVelocity, &mut UnitNet)>) {
    let _span = tracing::debug_span!("army_net_publish").entered();
    for &entity in &army.0 {
        if let Ok((unit, velocity, mut net_velocity, mut net)) = units.get_mut(entity) {
            net_velocity.0 = velocity.linear;
            net.set_if_neq(UnitNet {
                hp: unit.hp,
                aim: unit.aim,
            });
        }
    }
}

/// A digest of the physics world and every unit's battle state (64-bit FNV-1a).
#[must_use]
pub fn state_hash(world: &mut World) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325_u64;
    let mut add = |value: u64| {
        for byte in value.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01B3);
        }
    };
    if let Some(physics) = world.get_resource::<regia_physics::PhysicsWorld>() {
        add(physics.state_digest());
    }
    if let Some(army) = world.get_resource::<Army>() {
        for &entity in &army.0 {
            if let Some(unit) = world.get::<Unit>(entity) {
                add(u64::from(unit.hp) << 32 | u64::from(unit.cooldown));
                add(u64::from(unit.waypoint.x.to_bits()) << 32 | u64::from(unit.waypoint.z.to_bits()));
                add(u64::from(unit.aim.to_bits()));
                if unit.down > 0 {
                    add(u64::from(unit.down));
                }
            }
        }
    }
    if let Some(targeting) = world.get_resource::<Targeting>() {
        for shot in &targeting.flying {
            add(u64::from(shot.at.x.to_bits()) << 32 | u64::from(shot.at.z.to_bits()));
            add(u64::from(shot.at.y.to_bits()) << 32 | u64::from(shot.life));
        }
    }
    hash
}

/// Conservative spatial bounds of one unit, shared by scalar and batched queries.
pub(crate) fn body(at: Vec3) -> BroadBody {
    BroadBody::new(at.to_array(), 2.0, [at.y - 1.0, at.y + 1.0])
}

/// Every group but `group`.
pub(crate) fn enemy_mask(all_groups: u64, group: u8) -> u64 {
    all_groups & !(1 << group)
}

pub(crate) fn flat_squared(a: Vec3, b: Vec3) -> f32 {
    let (x, z) = (a.x - b.x, a.z - b.z);
    x * x + z * z
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_take_the_short_way() {
        use std::f32::consts::PI;
        assert!((turn(PI - 0.1, -PI + 0.1) - 0.2).abs() < 1e-5);
        assert!((turn(0.5, 0.2) + 0.3).abs() < 1e-5);
    }

    #[test]
    fn a_swept_shot_hits_at_the_near_side() {
        let center = Vec3::new(10.0, 0.0, 0.0);
        let t = sweep(Vec3::ZERO, Vec3::new(20.0, 0.0, 0.0), center).expect("hit");
        assert!((t - (10.0 - UNIT_RADIUS - SHOT_RADIUS) / 20.0).abs() < 1e-5);
        assert!(sweep(Vec3::ZERO, Vec3::new(5.0, 0.0, 0.0), center).is_none());
        assert!(sweep(Vec3::new(0.0, 9.0, 0.0), Vec3::new(20.0, 0.0, 0.0), center).is_none());
        assert!(sweep(Vec3::new(0.0, 0.0, 5.0), Vec3::new(20.0, 0.0, 0.0), center).is_none());
        assert_eq!(sweep(center, Vec3::X, center), Some(0.0));
    }

    #[test]
    fn enemy_masks_leave_out_the_own_group() {
        assert_eq!(enemy_mask(0b11, 0), 0b10);
        assert_eq!(enemy_mask(0b11, 1), 0b01);
        assert_eq!(enemy_mask(0xFF, 3), 0xF7);
    }

    #[test]
    fn the_sounds_build() {
        ArmySounds::new().expect("clips are valid");
    }
}
