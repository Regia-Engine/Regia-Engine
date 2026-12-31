// SPDX-License-Identifier: MPL-2.0
//! The kit's logic-graph events and the blackboard mirrors its conditions read.
//!
//! A kit event goes into the target entity's [`LogicInbox`] with a [`LogicEventPayload`]: the
//! event's other party is `event/other` and its quantity `event/amount` (spec 143 § 4.3). It is
//! raised only into an entity whose [`LogicGraph`] has a rule on that event, so a scene without
//! listeners allocates nothing; the inbox owns each raised name, one string per delivered event.
//!
//! The mirrors write a blackboard key only when its value changed: every write counts as one for
//! `BlackboardChanged` rules, so writing an unchanged value each step would fire them every step.

use regia_ai::logic::{LogicEvent, LogicEventPayload, LogicGraph, LogicInbox};
use regia_ai::{BbValue, Blackboard};
use regia_ecs::prelude::*;

/// A player entered a [`crate::KitTrigger`] (raised on the trigger; `event/other` = the entrant).
pub const TRIGGER_ENTER: &str = "trigger_enter";
/// An entity left a [`crate::KitTrigger`] (raised on the trigger; `event/other` = the entity).
pub const TRIGGER_EXIT: &str = "trigger_exit";
/// A [`crate::KitMover3d`] touched ground after being airborne (`event/amount` = the landing speed).
pub const LANDED: &str = "landed";
/// A [`crate::KitMover3d`] jumped (`event/amount` = the jump speed).
pub const JUMPED: &str = "jumped";
/// A [`crate::KitMover3d`] fell below [`crate::KitSettings::fell_out_y`].
pub const FELL_OUT: &str = "fell_out";
/// A [`crate::KitHealth`] lost health (`event/other` = the source, `event/amount` = the damage).
pub const DAMAGED: &str = "damaged";
/// A [`crate::KitHealth`] gained health (`event/amount` = the health gained).
pub const HEALED: &str = "healed";
/// A [`crate::KitHealth`] reached zero (`event/other` = the source of the last damage).
pub const DIED: &str = "died";
/// Raised on the collector of a [`crate::KitPickup`] (`event/other` = the pickup, `event/amount` =
/// the count).
pub const PICKED_UP: &str = "picked_up";
/// Raised on a [`crate::KitPickup`] when collected (`event/other` = the collector, `event/amount` =
/// the count).
pub const COLLECTED: &str = "collected";
/// A countdown finished (raised on its owner; `event/value` = the countdown's key).
pub const TIMER_DONE: &str = "timer_done";
/// The game was won (raised on every graph with a rule on it).
pub const GAME_WON: &str = "game_won";
/// The game was lost (raised on every graph with a rule on it).
pub const GAME_LOST: &str = "game_lost";

/// Every kit event name, in the order the agent guide lists them.
pub const KIT_EVENTS: [&str; 13] = [
    TRIGGER_ENTER,
    TRIGGER_EXIT,
    LANDED,
    JUMPED,
    FELL_OUT,
    DAMAGED,
    HEALED,
    DIED,
    PICKED_UP,
    COLLECTED,
    TIMER_DONE,
    GAME_WON,
    GAME_LOST,
];

/// The world board the kit's game state and countdowns live on (`world/game/<key>`).
pub const GAME_BOARD: &str = "game";

/// Whether `entity` has a logic graph with a rule on the entity event `name`.
#[must_use]
pub fn listens(world: &World, entity: Entity, name: &str) -> bool {
    world.get::<LogicGraph>(entity).is_some_and(|graph| {
        graph
            .def()
            .rules
            .iter()
            .any(|rule| matches!(&rule.event, LogicEvent::EntityEvent(n) if n == name))
    })
}

/// How many events an inbox without a graph in place may hold before kit events to it are dropped.
pub const UNDRAINED_INBOX_LIMIT: usize = 64;

/// Whether [`raise`] queues `name` for `target`: its graph has a rule on it, or the entity has a
/// [`LogicInbox`] but no graph in place. The logic runtime takes a graph out of its entity while it
/// ticks, so an action raising an event on its own entity (`kit::Win`, then a rule on `game_won` in
/// the same graph) finds the inbox alone; it is queued for the next step, up to
/// [`UNDRAINED_INBOX_LIMIT`] events so an inbox no graph drains stays bounded.
fn delivers(world: &World, target: Entity, name: &str) -> bool {
    if world.get::<LogicGraph>(target).is_some() {
        return listens(world, target, name);
    }
    world
        .get::<LogicInbox>(target)
        .is_some_and(|inbox| inbox.events.len() < UNDRAINED_INBOX_LIMIT)
}

/// Raises the kit event `name` on `target` with its payload; `false` when nothing was queued: the
/// target has no rule on it (see `delivers` in the source for a graph mid-tick) or is gone.
pub fn raise(
    world: &mut World,
    target: Entity,
    name: &str,
    other: Option<Entity>,
    amount: Option<BbValue>,
    value: Option<BbValue>,
) -> bool {
    if !delivers(world, target, name) {
        return false;
    }
    let Ok(mut e) = world.get_entity_mut(target) else {
        return false;
    };
    let payload = LogicEventPayload { other, amount, value };
    match e.get_mut::<LogicInbox>() {
        Some(mut inbox) => inbox.push_with(name, payload),
        None => {
            let mut inbox = LogicInbox::default();
            inbox.push_with(name, payload);
            e.insert(inbox);
        }
    }
    true
}

/// Raises `name` on every entity whose graph has a rule on it (and on an inbox whose graph is out
/// for its tick, as [`raise`] does), in entity-bit order; returns how many received it. `scratch` is
/// reused between calls.
pub fn broadcast(world: &mut World, name: &str, scratch: &mut Vec<Entity>) -> usize {
    scratch.clear();
    let mut graphs = world.query_filtered::<Entity, Or<(With<LogicGraph>, With<LogicInbox>)>>();
    scratch.extend(graphs.iter(world));
    scratch.sort_unstable_by_key(|e| e.to_bits());
    let mut sent = 0;
    for &target in scratch.iter() {
        if raise(world, target, name, None, None, None) {
            sent += 1;
        }
    }
    sent
}

/// Writes `value` under `key` on `entity`'s blackboard when it differs from what is there (module
/// docs). An entity without a blackboard gets one.
pub fn mirror(world: &mut World, entity: Entity, key: &str, value: &BbValue) {
    let Ok(mut e) = world.get_entity_mut(entity) else {
        return;
    };
    match e.get_mut::<Blackboard>() {
        Some(mut bb) => {
            if bb.get(key) != Some(value) {
                bb.assign(key, value);
            }
        }
        None => {
            let mut bb = Blackboard::new();
            bb.assign(key, value);
            e.insert(bb);
        }
    }
}

/// Writes `value` under `key` on board `board` of [`regia_ai::logic::LogicWorldBlackboards`] when it
/// differs; creates the resource and the board when missing.
pub fn mirror_world(world: &mut World, board: &str, key: &str, value: &BbValue) {
    let mut boards = world.get_resource_or_init::<regia_ai::logic::LogicWorldBlackboards>();
    if let Some(bb) = boards.boards.get_mut(board) {
        if bb.get(key) != Some(value) {
            bb.assign(key, value);
        }
        return;
    }
    boards.board_mut(board).assign(key, value);
}
