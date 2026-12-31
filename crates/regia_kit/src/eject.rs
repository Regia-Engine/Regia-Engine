// SPDX-License-Identifier: MPL-2.0
//! What an ejected logic graph (spec 143 § 4.5) calls to turn the parameters of a `kit::` action
//! into the arguments of its [`crate::api`] function.
//!
//! Each conversion reads the step's parameters the way the action's task reads them
//! ([`crate::tasks`]): the same keys, the same coercions, the same defaults. The eject descriptors
//! registered with the task docs name these functions by path, so an ejected rule calls
//! `regia_kit::api::damage(world, target, amount, source)` with values made here.

use regia_ai::BbValue;
use regia_ai::logic::LogicStep;
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_scene::Transform;

use crate::tasks::{entity, flag, number};

fn text(value: Option<&BbValue>) -> String {
    match value {
        Some(BbValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn named(text: String) -> Option<String> {
    if text.is_empty() { None } else { Some(text) }
}

/// `target`: the entity acted on; the graph's own entity when not given.
#[must_use]
pub fn target(step: &LogicStep<'_>) -> Entity {
    step.param("target").and_then(entity).unwrap_or(step.entity())
}

/// `source`: who caused it; the graph's own entity when not given.
#[must_use]
pub fn source(step: &LogicStep<'_>) -> Option<Entity> {
    Some(step.param("source").and_then(entity).unwrap_or(step.entity()))
}

/// `amount` as a number; 0 when not given.
#[must_use]
pub fn amount(step: &LogicStep<'_>) -> f32 {
    step.param("amount").and_then(number).unwrap_or(0.0)
}

/// `amount` as a whole count; 1 when not given.
#[must_use]
pub fn count(step: &LogicStep<'_>) -> i64 {
    step.param("amount").and_then(number).map_or(1, |n| n as i64)
}

/// `speed`, when given.
#[must_use]
pub fn speed(step: &LogicStep<'_>) -> Option<f32> {
    step.param("speed").and_then(number)
}

/// `value`, when given.
#[must_use]
pub fn value(step: &LogicStep<'_>) -> Option<f32> {
    step.param("value").and_then(number)
}

/// `seconds`; 0 when not given.
#[must_use]
pub fn seconds(step: &LogicStep<'_>) -> f32 {
    step.param("seconds").and_then(number).unwrap_or(0.0)
}

/// `enabled`; on when not given.
#[must_use]
pub fn enabled(step: &LogicStep<'_>) -> bool {
    step.param("enabled").and_then(flag).unwrap_or(true)
}

/// `paused`; on when not given.
#[must_use]
pub fn paused(step: &LogicStep<'_>) -> bool {
    step.param("paused").and_then(flag).unwrap_or(true)
}

/// `item` as text; empty when not given.
#[must_use]
pub fn item(step: &LogicStep<'_>) -> String {
    text(step.param("item"))
}

/// `item`, when it is a non-empty text.
#[must_use]
pub fn item_named(step: &LogicStep<'_>) -> Option<String> {
    named(item(step))
}

/// `key` as text; empty when not given.
#[must_use]
pub fn key(step: &LogicStep<'_>) -> String {
    text(step.param("key"))
}

/// `key`, when it is a non-empty text.
#[must_use]
pub fn key_named(step: &LogicStep<'_>) -> Option<String> {
    named(key(step))
}

fn axes(step: &LogicStep<'_>) -> (Option<f32>, Option<f32>, Option<f32>) {
    (
        step.param("x").and_then(number),
        step.param("y").and_then(number),
        step.param("z").and_then(number),
    )
}

/// The point the action names: `to` (a position value, or an entity whose position is used), else
/// `x`, `y`, `z`. `None` when none was given or the entity is gone.
#[must_use]
pub fn point(step: &LogicStep<'_>) -> Option<Vec3> {
    match step.param("to") {
        Some(BbValue::Vec3(p)) => return Some(*p),
        Some(other) => {
            if let Some(e) = entity(other) {
                return step.world().get::<Transform>(e).map(|t| t.translation);
            }
        }
        None => {}
    }
    let (x, y, z) = axes(step);
    if x.is_none() && y.is_none() && z.is_none() {
        return None;
    }
    Some(Vec3::new(x.unwrap_or(0.0), y.unwrap_or(0.0), z.unwrap_or(0.0)))
}

/// The velocity the action names: `to` as a vector value, else `x`, `y`, `z` (0 where not given).
#[must_use]
pub fn velocity(step: &LogicStep<'_>) -> Vec3 {
    if let Some(BbValue::Vec3(v)) = step.param("to") {
        return *v;
    }
    let (x, y, z) = axes(step);
    Vec3::new(x.unwrap_or(0.0), y.unwrap_or(0.0), z.unwrap_or(0.0))
}
