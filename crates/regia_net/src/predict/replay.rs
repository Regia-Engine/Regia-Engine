// SPDX-License-Identifier: MPL-2.0
//! One copy predicted in a network replay (spec 103 § 15, ADR-11213): the pieces the replay player
//! (`regia_framework::net_replay`) uses to run the game's predicted schedule on the recording's
//! local player between snapshots, and to check the result against the next recorded snapshot.
//!
//! A replay has no server and no input stream: the playback world is a client whose local peer is
//! the recorder, so every copy is a proxy and the live pipeline of the parent module (lead, input
//! history, rollback) never sees one. These functions run the same predicted schedule for a single
//! copy, made [`NetRole::Predicted`] only for the length of the run, and compare predicted
//! components with the registry's tolerances, as the live client does (spec 73 § 6.3).

use super::{
    NetResimulating, PredictionState, Snap, TickDrivenMotion, active, error_m, install_prediction,
    run_predicted_schedule, set_state, snapshot_all, tick_step_seconds_of, values_match, write_all,
};
use crate::model::{NetOwner, NetRole, NetTick};
use regia_ecs::prelude::*;
use regia_scene::transform::Transform;

/// The predicted components of one copy at one tick (the registry's [`super::predict`] types, in
/// registration order). Opaque: compare with [`replay_values_match`].
#[derive(Clone, Default)]
pub struct ReplayPredictedValues(Vec<Option<Snap>>);

impl std::fmt::Debug for ReplayPredictedValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayPredictedValues")
            .field("components", &self.0.iter().filter(|v| v.is_some()).count())
            .finish()
    }
}

impl ReplayPredictedValues {
    /// Whether no predicted component was present on the copy.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.iter().all(Option::is_none)
    }
}

/// Whether this world can predict a copy in playback: a predicted component is registered.
#[must_use]
pub fn replay_prediction_available(world: &World) -> bool {
    active(world).is_some_and(|r| !r.comps.is_empty())
}

/// The predicted components of `entity` now, or `None` without a registered predicted component.
#[must_use]
pub fn replay_snapshot(world: &World, entity: Entity) -> Option<ReplayPredictedValues> {
    let reg = active(world).filter(|r| !r.comps.is_empty())?;
    world.get_entity(entity).ok()?;
    Some(ReplayPredictedValues(snapshot_all(world, &reg, entity)))
}

/// Writes stored predicted components back onto `entity` (absent ones are left alone).
pub fn replay_write(world: &mut World, entity: Entity, values: &ReplayPredictedValues) {
    let Some(reg) = active(world) else {
        return;
    };
    if world.get_entity(entity).is_err() {
        return;
    }
    write_all(world, &reg, entity, &values.0);
}

/// Whether two stored values match under the registered tolerances (spec 73 § 6.1).
#[must_use]
pub fn replay_values_match(world: &World, a: &ReplayPredictedValues, b: &ReplayPredictedValues) -> bool {
    active(world).is_none_or(|reg| values_match(&reg, &a.0, &b.0))
}

/// The position error between two stored values, in meters, when they hold a pose.
#[must_use]
pub fn replay_error_m(world: &World, a: &ReplayPredictedValues, b: &ReplayPredictedValues) -> Option<f32> {
    active(world).and_then(|reg| error_m(&reg, &a.0, &b.0))
}

/// Poses `entity` alone when it carries [`TickDrivenMotion`]: every other copy in playback stays a
/// proxy on its snapshot pose (spec 103 § 15).
fn apply_tick_driven_motion_entity(world: &mut World, entity: Entity, tick: NetTick) {
    let step_s = tick_step_seconds_of(world);
    let Some(pose) = world
        .get::<TickDrivenMotion>(entity)
        .and_then(|m| m.pose_at(tick, step_s))
    else {
        return;
    };
    if let Ok(mut ent) = world.get_entity_mut(entity) {
        if let Some(mut t) = ent.get_mut::<Transform>() {
            if *t != pose {
                *t = pose;
            }
        } else {
            ent.insert(pose);
        }
    }
}

/// Runs the predicted schedule for `tick` with `entity` as a predicted copy: its [`NetRole`] is
/// `Predicted` for the run and goes back to what it was after. [`PredictionState::local_peer`] is the
/// copy's owner, so a predicted system that looks up its player's input finds the recorded player.
/// Only `entity`'s own [`TickDrivenMotion`] (if present) is posed at `tick`, leaving non-local
/// copies on their snapshot poses (spec 103 § 15).
/// `resimulating` marks a re-run after a correction (spec 73 § 9). Returns `false` (and runs nothing)
/// without a registered predicted component or when the entity is gone.
pub fn run_replay_tick(world: &mut World, entity: Entity, tick: NetTick, resimulating: bool) -> bool {
    if !replay_prediction_available(world) {
        return false;
    }
    let Ok(ent) = world.get_entity(entity) else {
        return false;
    };
    let _span = tracing::trace_span!("net_replay_predict").entered();
    let role = ent.get::<NetRole>().copied();
    let owner = ent.get::<NetOwner>().map(|o| o.0);
    install_prediction(world);
    world.entity_mut(entity).insert(NetRole::Predicted);
    set_state(world, tick.0, resimulating, false);
    world.resource_mut::<PredictionState>().local_peer = owner;
    apply_tick_driven_motion_entity(world, entity, tick);
    run_predicted_schedule(world);
    if let Ok(mut ent) = world.get_entity_mut(entity) {
        match role {
            Some(role) => {
                ent.insert(role);
            }
            None => {
                ent.remove::<NetRole>();
            }
        }
    }
    if resimulating {
        world.resource_mut::<NetResimulating>().0 = false;
        let mut state = world.resource_mut::<PredictionState>();
        state.resimulating = false;
        state.first_time = false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::{MotionMode, Tolerance, predict};
    use super::*;

    #[test]
    fn run_replay_tick_only_poses_local_tick_driven_motion() {
        let mut world = World::new();
        predict::<Transform>(&mut world, Tolerance::position(0.01)).expect("transform predicts");
        let motion = TickDrivenMotion {
            keys: vec![
                (0.0, Transform::from_translation(glam::Vec3::new(0.0, 0.0, 0.0))),
                (2.0, Transform::from_translation(glam::Vec3::new(0.0, 120.0, 0.0))),
            ],
            start_tick: NetTick(0),
            mode: MotionMode::Loop,
        };
        let local = world.spawn((Transform::default(), motion.clone())).id();
        let proxy_pose = Transform::from_translation(glam::Vec3::new(0.0, 42.0, 0.0));
        let proxy = world.spawn((proxy_pose, motion.clone())).id();

        let step_s = tick_step_seconds_of(&world);
        let want_local = motion.pose_at(NetTick(10), step_s).expect("pose");
        assert!(run_replay_tick(&mut world, local, NetTick(10), false));

        assert_eq!(*world.get::<Transform>(local).expect("local"), want_local);
        assert_eq!(
            *world.get::<Transform>(proxy).expect("proxy"),
            proxy_pose,
            "non-local TickDrivenMotion entity must stay on its snapshot pose"
        );
    }
}
