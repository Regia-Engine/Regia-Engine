// SPDX-License-Identifier: MPL-2.0
//! Timers (spec 143 § 4.2): named countdowns on the `game` world board.
//!
//! `kit::StartCountdown { key, seconds }` starts (or restarts) countdown `key`, owned by the graph
//! entity that started it. Each fixed step the remaining seconds go down by the step and are
//! mirrored to `world/game/<key>` (condition `Compare("world/game/<key>")`); at zero the countdown
//! ends and raises `timer_done` on its owner with `event/value` = the key. `kit::StopCountdown`
//! ends one without the event. `kit::Wait { seconds }` is the in-rule pause: an action that keeps
//! running until that many seconds of fixed steps have passed.

use regia_ai::BbValue;
use regia_ecs::prelude::*;

use crate::events::{self, GAME_BOARD, TIMER_DONE};

/// One running countdown.
#[derive(Reflect, Debug, Clone, PartialEq)]
pub struct KitCountdown {
    /// The key on the `game` board.
    pub key: String,
    /// The entity `timer_done` goes to.
    pub owner: Entity,
    /// Seconds left.
    pub remaining: f32,
}

/// The running countdowns, in start order.
#[derive(Resource, Reflect, Debug, Clone, Default, PartialEq)]
#[reflect(Resource, Default)]
pub struct KitCountdowns {
    /// The countdowns.
    pub running: Vec<KitCountdown>,
}

/// Reused buffers of [`kit_timers`].
#[derive(Default)]
pub(crate) struct TimerScratch {
    finished: Vec<KitCountdown>,
}

/// Step system: counts every countdown down, mirrors it, and ends the finished ones.
pub(crate) fn kit_timers(world: &mut World, mut work: Local<TimerScratch>) {
    let _span = tracing::trace_span!("kit.timers").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let dt = crate::fixed_dt(world);
    let work = &mut *work;
    let Some(mut countdowns) = world.get_resource_mut::<KitCountdowns>() else {
        return;
    };
    if countdowns.running.is_empty() {
        return;
    }
    let mut i = 0;
    while i < countdowns.running.len() {
        let c = &mut countdowns.running[i];
        c.remaining = (c.remaining - dt).max(0.0);
        if c.remaining <= 0.0 {
            work.finished.push(countdowns.running.remove(i));
        } else {
            i += 1;
        }
    }
    world.resource_scope(|world, countdowns: Mut<KitCountdowns>| {
        for c in &countdowns.running {
            events::mirror_world(world, GAME_BOARD, &c.key, &BbValue::Float(c.remaining));
        }
    });
    for done in work.finished.drain(..) {
        events::mirror_world(world, GAME_BOARD, &done.key, &BbValue::Float(0.0));
        let key = BbValue::String(done.key);
        events::raise(world, done.owner, TIMER_DONE, None, None, Some(key));
    }
}
