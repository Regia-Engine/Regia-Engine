// SPDX-License-Identifier: MPL-2.0
//! Damage and health (spec 143 § 4.2).
//!
//! [`KitHealth`] starts at `max` the first step it is seen. Damage (from `kit::Damage`,
//! [`crate::api::damage`] or a [`KitDamageOnTouch`]) is refused while the entity is invulnerable;
//! applied damage starts `invulnerable_s` seconds of invulnerability, raises `damaged` with
//! `event/other` = the source and `event/amount` = the damage, and `died` when health reaches zero.
//! A dead entity takes no more damage or healing until `kit::SetHealth` gives it health again.
//! Health is mirrored into the entity blackboard as `health` (condition `Compare("entity/health")`).
//!
//! [`KitDamageOnTouch`] damages every [`KitHealth`] entity of another team whose position (inflated
//! by its own hitbox) is inside the toucher's [`KitHitbox`] shape.

use regia_ecs::prelude::*;
use regia_scene::Transform;

use crate::KitHitbox;
use crate::shape::KitShape;

/// Health (module docs).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitHealth {
    /// Full health.
    pub max: f32,
    /// The team; touch damage skips its own team, and trigger filter `Team` reads it.
    pub team: u8,
    /// Seconds of invulnerability after taking damage.
    pub invulnerable_s: f32,
    /// Current health (set to `max` on the first step unless already started).
    pub current: f32,
    /// Seconds of invulnerability left.
    pub invulnerable_left: f32,
    /// Whether health reached zero (`died` was raised).
    pub dead: bool,
    /// Whether `current` was initialized.
    pub started: bool,
}

impl Default for KitHealth {
    fn default() -> Self {
        Self::new(100.0)
    }
}

impl KitHealth {
    /// Full health `max`, team 0, no invulnerability window.
    #[must_use]
    pub fn new(max: f32) -> Self {
        Self {
            max,
            team: 0,
            invulnerable_s: 0.0,
            current: max,
            invulnerable_left: 0.0,
            dead: false,
            started: false,
        }
    }

    /// The same health on `team`.
    #[must_use]
    pub fn on_team(mut self, team: u8) -> Self {
        self.team = team;
        self
    }

    /// The same health with an invulnerability window of `seconds` after each hit.
    #[must_use]
    pub fn with_invulnerability(mut self, seconds: f32) -> Self {
        self.invulnerable_s = seconds;
        self
    }
}

/// Damages other teams' [`KitHealth`] entities its [`KitHitbox`] touches (module docs).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitDamageOnTouch {
    /// Damage per touch (repeated touches are throttled by the target's invulnerability).
    pub amount: f32,
    /// The toucher's team; targets on it are skipped.
    pub team: u8,
}

impl Default for KitDamageOnTouch {
    fn default() -> Self {
        Self {
            amount: 10.0,
            team: 1,
        }
    }
}

/// Reused buffers of [`kit_health`] and [`kit_touch_damage`].
#[derive(Default)]
pub(crate) struct HealthScratch {
    entities: Vec<Entity>,
    touchers: Vec<(
        Entity,
        regia_core::math::Vec3,
        regia_core::math::Quat,
        KitShape,
        f32,
        u8,
    )>,
    hits: Vec<(Entity, Entity, f32)>,
}

/// Step system: starts new health, counts invulnerability down, and mirrors `health`.
pub(crate) fn kit_health(
    world: &mut World,
    healths: &mut QueryState<Entity, With<KitHealth>>,
    mut work: Local<HealthScratch>,
) {
    let _span = tracing::trace_span!("kit.health").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let dt = crate::fixed_dt(world);
    let work = &mut *work;
    work.entities.clear();
    work.entities.extend(healths.iter(world));
    work.entities.sort_unstable_by_key(|e| e.to_bits());
    for &entity in &work.entities {
        let Some(mut h) = world.get_mut::<KitHealth>(entity) else {
            continue;
        };
        if !h.started {
            h.started = true;
            h.current = h.max;
        }
        if h.invulnerable_left > 0.0 {
            h.invulnerable_left = (h.invulnerable_left - dt).max(0.0);
        }
        let current = h.current;
        crate::events::mirror(world, entity, "health", &regia_ai::BbValue::Float(current));
    }
}

/// Step system: applies [`KitDamageOnTouch`] (module docs).
pub(crate) fn kit_touch_damage(
    world: &mut World,
    touchers: &mut QueryState<(Entity, &Transform, &KitDamageOnTouch, Option<&KitHitbox>)>,
    targets: &mut QueryState<(Entity, &Transform, &KitHealth, Option<&KitHitbox>)>,
    mut work: Local<HealthScratch>,
) {
    let _span = tracing::trace_span!("kit.touch_damage").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let work = &mut *work;
    work.touchers.clear();
    work.touchers.extend(touchers.iter(world).map(|(e, t, d, hb)| {
        let shape = hb.map_or(KitShape::default(), |h| h.shape);
        (e, t.translation, t.rotation, shape, d.amount, d.team)
    }));
    if work.touchers.is_empty() {
        return;
    }
    work.touchers.sort_unstable_by_key(|t| t.0.to_bits());
    work.hits.clear();
    for &(toucher, center, rotation, shape, amount, team) in &work.touchers {
        for (target, t, h, hb) in targets.iter(world) {
            if target == toucher || h.team == team || h.dead || h.invulnerable_left > 0.0 {
                continue;
            }
            let reach = hb.map_or(0.0, |b| b.shape.bounding_radius());
            if shape.contains(center, rotation, t.translation, reach) {
                work.hits.push((target, toucher, amount));
            }
        }
    }
    work.hits
        .sort_unstable_by_key(|&(target, toucher, _)| (target.to_bits(), toucher.to_bits()));
    for &(target, toucher, amount) in &work.hits {
        crate::api::damage(world, target, amount, Some(toucher));
    }
}
