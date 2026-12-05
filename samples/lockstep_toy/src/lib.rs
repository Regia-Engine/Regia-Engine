// SPDX-License-Identifier: MIT-0
//! Lockstep Toy: a two-system lockstep sim in the ECS (ADR-8527), headless.
//!
//! Motes drift across an integer field ([`drift`]); a [`harvest`] step spends their energy,
//! despawns the empty ones and spawns a newcomer every fourth step from the sim's own LCG. Both are
//! lockstep systems in [`LockstepStep`], chained so they have one order. The sim's state is only
//! integers in registered components ([`Mote`], [`Tally`]), so it is the same bits on every platform
//! (no floats, no hash-map iteration).
//!
//! [`LockstepToyPlugin`] wires the engine's lockstep pieces:
//!
//! - Every lockstep entity is spawned with `spawn_det`, so it carries a
//!   [`DetEntityId`] issued in command order.
//! - [`DesyncHashPlugin::lockstep`](regia::framework::desync_hash::DesyncHashPlugin::lockstep) hashes
//!   `drift` and `harvest` after every step, ordered by that id: the presentation entities a
//!   [`sparkle`] system spawns (any number, any order) never move a word.
//! - The registered columns are what `save_lockstep_world` / `sim.lockstep_snapshot` save and
//!   `load_lockstep_world` / `sim.lockstep_restore` restore.
//! - In debug builds, `App::finish_plugins` refuses the schedule if two systems touched lockstep state
//!   without an order.

use regia::framework::desync_hash::{DesyncHashPlugin, Systems};
use regia::framework::lockstep_ecs::{DetCommandsExt, DetEntityId, DetIdsFull, spawn_det_in};
use regia::prelude::*;
use serde::{Deserialize, Serialize};

/// The desync systems: one word each.
pub const SYSTEMS: Systems<2> = Systems::new(["drift", "harvest"]);
/// The field is `0..FIELD` on both axes; motes wrap around.
pub const FIELD: i32 = 4096;
/// Motes spawned at the start.
pub const START_MOTES: i32 = 16;

/// A drifting mote: position, velocity and energy, all integers.
#[derive(Component, Reflect, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[reflect(Component, Default)]
pub struct Mote {
    /// Position, `0..FIELD`.
    pub x: i32,
    /// Position, `0..FIELD`.
    pub y: i32,
    /// Velocity per step.
    pub vx: i32,
    /// Velocity per step.
    pub vy: i32,
    /// Spent by [`harvest`]; at 0 the mote is despawned.
    pub energy: u32,
}

/// The sim's one bookkeeping entity: steps run, motes harvested, the LCG state.
#[derive(Component, Reflect, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[reflect(Component, Default)]
pub struct Tally {
    /// Lockstep steps run.
    pub steps: u64,
    /// Motes despawned at energy 0.
    pub harvested: u64,
    /// The sim's random state (an LCG; only [`harvest`] draws from it).
    pub rng: u64,
}

/// A presentation entity: never hashed, never saved, spawned differently on every peer.
#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
pub struct Sparkle;

/// How many [`Sparkle`]s [`sparkle`] spawns per frame (a peer-local setting).
#[derive(Resource, Clone, Copy, Debug, Default)]
pub struct Presentation(pub u32);

/// The lockstep systems' set.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LockstepStep;

fn lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state >> 33
}

/// Step 1: every mote moves by its velocity and wraps around the field.
pub fn drift(mut motes: Query<&mut Mote>) {
    for mut mote in &mut motes {
        mote.x = (mote.x + mote.vx).rem_euclid(FIELD);
        mote.y = (mote.y + mote.vy).rem_euclid(FIELD);
    }
}

/// Step 2: count the step, spend energy by quadrant, despawn the empty motes (in id order, so the id
/// free list is the same on every peer) and spawn one every fourth step.
pub fn harvest(
    mut commands: Commands,
    mut tally: Query<&mut Tally>,
    mut motes: Query<(Entity, &mut Mote, &DetEntityId)>,
) {
    let Ok(mut tally) = tally.single_mut() else {
        return;
    };
    tally.steps += 1;
    let mut rows: Vec<_> = motes.iter_mut().collect();
    rows.sort_by_key(|(_, _, id)| **id);
    for (entity, mut mote, _) in rows {
        let cost = 1 + u32::from(mote.x >= FIELD / 2) + u32::from(mote.y >= FIELD / 2);
        mote.energy = mote.energy.saturating_sub(cost);
        if mote.energy == 0 {
            tally.harvested += 1;
            commands.despawn_det(entity);
        }
    }
    if tally.steps.is_multiple_of(4) {
        let r = lcg(&mut tally.rng);
        commands.spawn_det(new_mote(r));
    }
}

fn new_mote(r: u64) -> Mote {
    Mote {
        x: (r % FIELD as u64) as i32,
        y: ((r >> 12) % FIELD as u64) as i32,
        vx: ((r >> 3) % 33) as i32 - 16,
        vy: ((r >> 8) % 33) as i32 - 16,
        energy: 60 + ((r >> 16) % 120) as u32,
    }
}

/// Presentation: spawns [`Presentation`] sparkles a frame. Not lockstep code and unordered with it.
pub fn sparkle(mut commands: Commands, presentation: Option<Res<Presentation>>) {
    for _ in 0..presentation.map_or(0, |p| p.0) {
        commands.spawn(Sparkle);
    }
}

/// The lockstep systems, the presentation system and the lockstep desync hash, recording in `Update`
/// (one lockstep step per frame).
pub struct LockstepToyPlugin;

impl Plugin for LockstepToyPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<Mote>()
            .register_type::<Tally>()
            .register_type::<Sparkle>()
            .add_systems(Update, (drift, harvest).chain().in_set(LockstepStep))
            .add_systems(Update, sparkle)
            .add_plugins(
                DesyncHashPlugin::lockstep(SYSTEMS)
                    .lockstep_component::<Mote>("drift")
                    .lockstep_component::<Tally>("harvest")
                    .in_schedule(Update)
                    .after(LockstepStep),
            );
    }
}

/// Spawn the starting state: the [`Tally`] and [`START_MOTES`] motes, all with lockstep ids.
pub fn seed(world: &mut World, seed: u64) -> Result<(), DetIdsFull> {
    let mut rng = seed;
    spawn_det_in(
        world,
        Tally {
            steps: 0,
            harvested: 0,
            rng: seed,
        },
    )?;
    for _ in 0..START_MOTES {
        let r = lcg(&mut rng);
        spawn_det_in(world, new_mote(r))?;
    }
    Ok(())
}

/// A headless app: `MinimalPlugins`, the toy and its seeded state; `presentation` sparkles a frame,
/// plus `early` sparkles spawned before the lockstep state. Plugins are not finished yet (add more,
/// then call `finish_plugins`).
pub fn headless_app(presentation: u32, early: u32) -> Result<App, DetIdsFull> {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .insert_resource(Presentation(presentation))
        .add_plugins(LockstepToyPlugin);
    let world = app.world_mut();
    for _ in 0..early {
        world.spawn(Sparkle);
    }
    seed(world, 0x5eed)?;
    Ok(app)
}
