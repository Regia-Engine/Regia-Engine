// SPDX-License-Identifier: MPL-2.0
//! The kit's actions as plain functions (spec 143 § 4.2): each `kit::` task calls the function of
//! the same name here, so Rust game code gets the same behavior, events included, without a logic
//! graph. Every function works on a `&mut World` and returns whether it did anything (a missing
//! component, a dead target or a refused change returns `false` or `None`).

use regia_ai::BbValue;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::Transform;

use crate::events::{self, COLLECTED, DAMAGED, DIED, GAME_BOARD, GAME_LOST, GAME_WON, HEALED, PICKED_UP};
use crate::game_flow::{KitGameState, KitPlayState, sync_game_board};
use crate::health::KitHealth;
use crate::input::KitInputMap;
use crate::movement::{KitMover3d, LaunchCarry};
use crate::pickup::{KitInventory, KitPickup};
use crate::timer::{KitCountdown, KitCountdowns};
use crate::trigger::KitTrigger;

// ---- Input ----

/// Turns `entity`'s input on or off (`kit::SetInputEnabled`); `false` without a [`KitInputMap`].
pub fn set_input_enabled(world: &mut World, entity: Entity, enabled: bool) -> bool {
    match world.get_mut::<KitInputMap>(entity) {
        Some(mut map) => {
            if map.enabled != enabled {
                map.enabled = enabled;
            }
            true
        }
        None => false,
    }
}

// ---- Movement ----

/// Turns `entity`'s movement input on or off (`kit::SetMoveEnabled`); `false` without a
/// [`KitMover3d`].
pub fn set_move_enabled(world: &mut World, entity: Entity, enabled: bool) -> bool {
    match world.get_mut::<KitMover3d>(entity) {
        Some(mut mover) => {
            if mover.enabled != enabled {
                mover.enabled = enabled;
            }
            true
        }
        None => false,
    }
}

/// Sets `entity`'s move speed in meters per second (`kit::SetSpeed`); `false` without a
/// [`KitMover3d`].
pub fn set_speed(world: &mut World, entity: Entity, speed: f32) -> bool {
    match world.get_mut::<KitMover3d>(entity) {
        Some(mut mover) => {
            mover.speed = speed.max(0.0);
            true
        }
        None => false,
    }
}

/// Moves `entity` to `to` at once and stops a [`KitMover3d`]'s velocity (`kit::Teleport`).
pub fn teleport(world: &mut World, entity: Entity, to: Vec3) -> bool {
    let Some(mut t) = world.get_mut::<Transform>(entity) else {
        return false;
    };
    t.translation = to;
    if let Some(mut mover) = world.get_mut::<KitMover3d>(entity) {
        mover.velocity = Vec3::ZERO;
        mover.grounded = false;
    }
    world.entity_mut(entity).remove::<LaunchCarry>();
    true
}

/// Adds `velocity` to a [`KitMover3d`]'s velocity and, when it points up, lifts it off the ground
/// (`kit::Launch`). The horizontal part stays, on top of the walk, until the mover lands.
pub fn launch(world: &mut World, entity: Entity, velocity: Vec3) -> bool {
    match world.get_mut::<KitMover3d>(entity) {
        Some(mut mover) => {
            mover.velocity += velocity;
            if velocity.y > 0.0 {
                mover.grounded = false;
            }
        }
        None => return false,
    }
    if velocity.x != 0.0 || velocity.z != 0.0 {
        let mut carry = world.get::<LaunchCarry>(entity).copied().unwrap_or_default();
        carry.0 += Vec3::new(velocity.x, 0.0, velocity.z);
        world.entity_mut(entity).insert(carry);
    }
    true
}

/// How close [`move_toward`] must get to count as arrived, meters.
pub const ARRIVE_DISTANCE: f32 = 0.05;

/// Moves `entity` up to `speed * dt` meters toward `to` (`kit::MoveTo`, one step of it). A
/// [`KitMover3d`] moves only horizontally (its gravity owns the height). `Some(true)` when it
/// arrived, `Some(false)` while on the way, `None` without a `Transform`.
pub fn move_toward(world: &mut World, entity: Entity, to: Vec3, speed: f32, dt: f32) -> Option<bool> {
    let horizontal = world.get::<KitMover3d>(entity).is_some();
    let mut t = world.get_mut::<Transform>(entity)?;
    let mut goal = to;
    if horizontal {
        goal.y = t.translation.y;
    }
    let delta = goal - t.translation;
    let distance = delta.length();
    if distance <= ARRIVE_DISTANCE {
        return Some(true);
    }
    let step = (speed.max(0.0) * dt).min(distance);
    t.translation += delta * (step / distance);
    Some(distance - step <= ARRIVE_DISTANCE)
}

/// The rotation about Y that turns -Z (forward) toward `dir` on the ground plane; `None` when `dir`
/// has no horizontal part. Square roots only, so it is the same on every machine.
#[must_use]
pub fn yaw_toward(dir: Vec3) -> Option<Quat> {
    let flat = Vec3::new(dir.x, 0.0, dir.z);
    let len = flat.length();
    if len <= 1e-6 {
        return None;
    }
    let (dx, dz) = (flat.x / len, flat.z / len);
    // Half-way quaternion between -Z and the direction: axis (0, -dx, 0), w = 1 + dot(-Z, dir).
    let w = 1.0 - dz;
    if w <= 1e-6 {
        return Some(Quat::from_xyzw(0.0, 1.0, 0.0, 0.0));
    }
    Some(Quat::from_xyzw(0.0, -dx, 0.0, w).normalize())
}

/// Turns `entity` about Y to face `point` (`kit::FacePoint`); `false` without a `Transform` or
/// when the point is straight above or below.
pub fn face_point(world: &mut World, entity: Entity, point: Vec3) -> bool {
    let Some(mut t) = world.get_mut::<Transform>(entity) else {
        return false;
    };
    match yaw_toward(point - t.translation) {
        Some(rotation) => {
            t.rotation = rotation;
            true
        }
        None => false,
    }
}

// ---- Triggers ----

/// Turns a [`KitTrigger`] on or off (`kit::SetTriggerEnabled`); a disabled trigger raises
/// `trigger_exit` for what is inside on the next step.
pub fn set_trigger_enabled(world: &mut World, entity: Entity, enabled: bool) -> bool {
    match world.get_mut::<KitTrigger>(entity) {
        Some(mut trigger) => {
            if trigger.enabled != enabled {
                trigger.enabled = enabled;
            }
            true
        }
        None => false,
    }
}

// ---- Damage and health ----

fn start_health(h: &mut KitHealth) {
    if !h.started {
        h.started = true;
        h.current = h.max;
    }
}

/// Damages `target` by `amount` from `source` (`kit::Damage`; module docs of [`crate::health`]).
/// `false` when the target has no [`KitHealth`], is dead or invulnerable, or `amount` is not
/// positive.
pub fn damage(world: &mut World, target: Entity, amount: f32, source: Option<Entity>) -> bool {
    if amount.is_nan() || amount <= 0.0 {
        return false;
    }
    let Some(mut h) = world.get_mut::<KitHealth>(target) else {
        return false;
    };
    start_health(&mut h);
    if h.dead || h.invulnerable_left > 0.0 {
        return false;
    }
    h.current = (h.current - amount).max(0.0);
    h.invulnerable_left = h.invulnerable_s.max(0.0);
    let died = h.current <= 0.0;
    if died {
        h.dead = true;
    }
    let current = h.current;
    events::mirror(world, target, "health", &BbValue::Float(current));
    events::raise(world, target, DAMAGED, source, Some(BbValue::Float(amount)), None);
    if died {
        events::raise(world, target, DIED, source, None, None);
    }
    true
}

/// Heals `target` by `amount`, up to its max (`kit::Heal`); `false` when it has no [`KitHealth`],
/// is dead, or is already full.
pub fn heal(world: &mut World, target: Entity, amount: f32) -> bool {
    if amount.is_nan() || amount <= 0.0 {
        return false;
    }
    let Some(mut h) = world.get_mut::<KitHealth>(target) else {
        return false;
    };
    start_health(&mut h);
    if h.dead || h.current >= h.max {
        return false;
    }
    let before = h.current;
    h.current = (h.current + amount).min(h.max);
    let (current, gained) = (h.current, h.current - before);
    events::mirror(world, target, "health", &BbValue::Float(current));
    events::raise(world, target, HEALED, None, Some(BbValue::Float(gained)), None);
    true
}

/// Sets `target`'s health to `value` (clamped to 0..=max; `kit::SetHealth`). Zero kills it
/// (`died`); a positive value brings a dead entity back.
pub fn set_health(world: &mut World, target: Entity, value: f32) -> bool {
    let Some(mut h) = world.get_mut::<KitHealth>(target) else {
        return false;
    };
    h.started = true;
    let value = if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, h.max)
    };
    h.current = value;
    let died = value <= 0.0 && !h.dead;
    h.dead = value <= 0.0;
    events::mirror(world, target, "health", &BbValue::Float(value));
    if died {
        events::raise(world, target, DIED, None, None, None);
    }
    true
}

/// Sets `target`'s health to zero regardless of invulnerability and raises `died` (`kit::Kill`);
/// `false` without [`KitHealth`] or when already dead.
pub fn kill(world: &mut World, target: Entity, source: Option<Entity>) -> bool {
    let Some(mut h) = world.get_mut::<KitHealth>(target) else {
        return false;
    };
    if h.dead {
        return false;
    }
    h.started = true;
    h.current = 0.0;
    h.dead = true;
    events::mirror(world, target, "health", &BbValue::Float(0.0));
    events::raise(world, target, DIED, source, None, None);
    true
}

// ---- Pickups ----

fn mirror_item(world: &mut World, entity: Entity, item: &str, count: i64) {
    let key = format!("items/{item}");
    events::mirror(world, entity, &key, &BbValue::Int(count));
}

/// Adds `amount` of `item` to `target`'s [`KitInventory`] (`kit::GiveItem`; an entity without one
/// gets one). Returns the new count; `None` when `amount` is not positive or the entity is gone.
pub fn give_item(world: &mut World, target: Entity, item: &str, amount: i64) -> Option<i64> {
    if amount <= 0 {
        return None;
    }
    let mut e = world.get_entity_mut(target).ok()?;
    if !e.contains::<KitInventory>() {
        e.insert(KitInventory::default());
    }
    let mut inv = e.get_mut::<KitInventory>()?;
    let count = match inv.items.get_mut(item) {
        Some(c) => {
            *c = c.saturating_add(amount);
            *c
        }
        None => {
            inv.items.insert(item.to_string(), amount);
            amount
        }
    };
    mirror_item(world, target, item, count);
    Some(count)
}

/// Removes `amount` of `item` from `target`'s [`KitInventory`] (`kit::TakeItem`). Returns the new
/// count; `None` (and nothing taken) when it holds fewer than `amount`.
pub fn take_item(world: &mut World, target: Entity, item: &str, amount: i64) -> Option<i64> {
    if amount <= 0 {
        return None;
    }
    let mut inv = world.get_mut::<KitInventory>(target)?;
    let c = inv.items.get_mut(item)?;
    if *c < amount {
        return None;
    }
    *c -= amount;
    let count = *c;
    mirror_item(world, target, item, count);
    Some(count)
}

/// `collector` takes the available `pickup` (module docs of [`crate::pickup`]): the inventory
/// count, `picked_up` on the collector and `collected` on the pickup. `false` when the pickup is
/// not available or the collector no longer exists.
pub fn collect(world: &mut World, pickup: Entity, collector: Entity) -> bool {
    let Some(p) = world.get::<KitPickup>(pickup) else {
        return false;
    };
    if !p.available || p.amount <= 0 {
        return false;
    }
    let amount = p.amount;
    let item = p.item.clone();
    // The pickup stays available when the collector is gone.
    if give_item(world, collector, &item, amount).is_none() {
        return false;
    }
    if let Some(mut p) = world.get_mut::<KitPickup>(pickup) {
        p.available = false;
        p.respawn_left = p.respawn_s.max(0.0);
    }
    events::raise(
        world,
        collector,
        PICKED_UP,
        Some(pickup),
        Some(BbValue::Int(amount)),
        None,
    );
    events::raise(
        world,
        pickup,
        COLLECTED,
        Some(collector),
        Some(BbValue::Int(amount)),
        None,
    );
    true
}

// ---- Timers ----

/// Starts (or restarts) countdown `key` of `seconds`, owned by `owner` (`kit::StartCountdown`).
pub fn start_countdown(world: &mut World, owner: Entity, key: &str, seconds: f32) {
    let seconds = if seconds.is_nan() { 0.0 } else { seconds.max(0.0) };
    let mut countdowns = world.get_resource_or_init::<KitCountdowns>();
    match countdowns.running.iter_mut().find(|c| c.key == key) {
        Some(c) => {
            c.owner = owner;
            c.remaining = seconds;
        }
        None => countdowns.running.push(KitCountdown {
            key: key.to_string(),
            owner,
            remaining: seconds,
        }),
    }
    events::mirror_world(world, GAME_BOARD, key, &BbValue::Float(seconds));
}

/// Ends countdown `key` without `timer_done` (`kit::StopCountdown`); `false` when none runs.
pub fn stop_countdown(world: &mut World, key: &str) -> bool {
    let Some(mut countdowns) = world.get_resource_mut::<KitCountdowns>() else {
        return false;
    };
    let Some(i) = countdowns.running.iter().position(|c| c.key == key) else {
        return false;
    };
    countdowns.running.remove(i);
    true
}

// ---- Game flow ----

/// Adds `amount` (may be negative) to the score (`kit::AddScore`); returns the new score.
pub fn add_score(world: &mut World, amount: i64) -> i64 {
    let mut game = world.get_resource_or_init::<KitGameState>();
    game.score = game.score.saturating_add(amount);
    let score = game.score;
    sync_game_board(world);
    score
}

/// Adds `amount` (may be negative) to the lives (`kit::AddLives`); returns the lives left. Lives
/// that drop from above zero to zero or below while playing lose the game.
pub fn add_lives(world: &mut World, amount: i64) -> i64 {
    let mut game = world.get_resource_or_init::<KitGameState>();
    let before = game.lives;
    game.lives = game.lives.saturating_add(amount);
    let lives = game.lives;
    let playing = game.state == KitPlayState::Playing;
    sync_game_board(world);
    if before > 0 && lives <= 0 && playing {
        lose(world);
    }
    lives
}

fn finish(world: &mut World, state: KitPlayState, event: &str) -> bool {
    let mut game = world.get_resource_or_init::<KitGameState>();
    if matches!(game.state, KitPlayState::Won | KitPlayState::Lost) {
        return false;
    }
    game.state = state;
    sync_game_board(world);
    let mut scratch = Vec::new();
    events::broadcast(world, event, &mut scratch);
    true
}

/// Wins the game and raises `game_won` on every graph with a rule on it (`kit::Win`); `false` when
/// it was already won or lost.
pub fn win(world: &mut World) -> bool {
    finish(world, KitPlayState::Won, GAME_WON)
}

/// Loses the game and raises `game_lost` on every graph with a rule on it (`kit::Lose`); `false`
/// when it was already won or lost.
pub fn lose(world: &mut World) -> bool {
    finish(world, KitPlayState::Lost, GAME_LOST)
}

/// Pauses or resumes the kit (`kit::Pause`): paused, the kit's step systems skip their work. Has
/// no effect once the game is won or lost; returns whether the state changed.
pub fn pause(world: &mut World, paused: bool) -> bool {
    let mut game = world.get_resource_or_init::<KitGameState>();
    let next = match (game.state, paused) {
        (KitPlayState::Playing, true) => KitPlayState::Paused,
        (KitPlayState::Paused, false) => KitPlayState::Playing,
        _ => return false,
    };
    game.state = next;
    sync_game_board(world);
    true
}
