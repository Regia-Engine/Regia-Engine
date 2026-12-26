// SPDX-License-Identifier: MPL-2.0
//! Triggers (spec 143 § 4.2): a volume that raises `trigger_enter` and `trigger_exit` on itself
//! when a matching entity's position crosses into or out of it.
//!
//! The test is the entity's `Transform` translation against the trigger's [`KitShape`], inflated by
//! the bounding radius of the entity's [`crate::KitHitbox`] when it has one. Candidates are checked in
//! entity-bit order, so two runs raise the same events in the same order. A disabled trigger
//! (`kit::SetTriggerEnabled`) raises `trigger_exit` for everything inside and then stays quiet.

use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_scene::Transform;
use regia_scene::components::Tags;

use crate::KitHitbox;
use crate::events::{self, TRIGGER_ENTER, TRIGGER_EXIT};
use crate::health::KitHealth;
use crate::input::KitInputMap;
use crate::shape::KitShape;

/// Who sets a [`KitTrigger`] off.
#[derive(Reflect, Debug, Clone, PartialEq, Eq, Default)]
#[reflect(Default)]
pub enum KitFilter {
    /// Entities with a [`KitInputMap`] (the kit's players).
    #[default]
    Player,
    /// Entities whose [`KitHealth`] is on this team.
    Team(u8),
    /// Entities whose `Tags` contain this tag.
    Tag(String),
}

/// A trigger volume (module docs).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitTrigger {
    /// The volume, around the entity's position.
    pub shape: KitShape,
    /// Who sets it off.
    pub filter: KitFilter,
    /// Off: raises nothing (`kit::SetTriggerEnabled`).
    pub enabled: bool,
    /// The entities inside now, in entity-bit order (written by the kit).
    pub inside: Vec<Entity>,
}

impl Default for KitTrigger {
    fn default() -> Self {
        Self {
            shape: KitShape::default(),
            filter: KitFilter::Player,
            enabled: true,
            inside: Vec::new(),
        }
    }
}

impl KitTrigger {
    /// A trigger of `shape` that `filter` sets off.
    #[must_use]
    pub fn new(shape: KitShape, filter: KitFilter) -> Self {
        Self {
            shape,
            filter,
            ..Self::default()
        }
    }
}

/// One entity a trigger may hold, gathered once per step.
#[derive(Clone, Copy)]
struct Candidate {
    entity: Entity,
    position: Vec3,
    reach: f32,
    player: bool,
    team: Option<u8>,
}

/// What [`kit_triggers`] reads of each entity that may cross a trigger.
type CandidateQuery = (
    Entity,
    &'static Transform,
    Has<KitInputMap>,
    Option<&'static KitHealth>,
    Option<&'static KitHitbox>,
);

/// Reused buffers of [`kit_triggers`].
#[derive(Default)]
pub(crate) struct TriggerScratch {
    triggers: Vec<Entity>,
    candidates: Vec<Candidate>,
    now: Vec<Entity>,
    raised: Vec<(Entity, &'static str, Entity)>,
}

fn matches(world: &World, filter: &KitFilter, c: &Candidate) -> bool {
    match filter {
        KitFilter::Player => c.player,
        KitFilter::Team(team) => c.team == Some(*team),
        KitFilter::Tag(tag) => world.get::<Tags>(c.entity).is_some_and(|t| t.contains(tag)),
    }
}

/// Step system: updates every [`KitTrigger`]'s `inside` list and raises its events.
pub(crate) fn kit_triggers(
    world: &mut World,
    triggers: &mut QueryState<Entity, (With<KitTrigger>, With<Transform>)>,
    candidates: &mut QueryState<CandidateQuery>,
    mut work: Local<TriggerScratch>,
) {
    let _span = tracing::trace_span!("kit.triggers").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let work = &mut *work;
    work.triggers.clear();
    work.triggers.extend(triggers.iter(world));
    work.triggers.sort_unstable_by_key(|e| e.to_bits());
    work.candidates.clear();
    work.candidates.extend(
        candidates
            .iter(world)
            .map(|(entity, t, player, health, hitbox)| Candidate {
                entity,
                position: t.translation,
                reach: hitbox.map_or(0.0, |h| h.shape.bounding_radius()),
                player,
                team: health.map(|h| h.team),
            }),
    );
    work.candidates.sort_unstable_by_key(|c| c.entity.to_bits());
    work.raised.clear();
    for &trigger in &work.triggers {
        let (Some(spec), Some(t)) = (world.get::<KitTrigger>(trigger), world.get::<Transform>(trigger))
        else {
            continue;
        };
        let (center, rotation): (Vec3, Quat) = (t.translation, t.rotation);
        work.now.clear();
        if spec.enabled {
            for c in &work.candidates {
                if c.entity != trigger
                    && matches(world, &spec.filter, c)
                    && spec.shape.contains(center, rotation, c.position, c.reach)
                {
                    work.now.push(c.entity);
                }
            }
        }
        if spec.inside == work.now {
            continue;
        }
        for &e in &spec.inside {
            if work
                .now
                .binary_search_by_key(&e.to_bits(), |x| x.to_bits())
                .is_err()
            {
                work.raised.push((trigger, TRIGGER_EXIT, e));
            }
        }
        for &e in &work.now {
            if spec
                .inside
                .binary_search_by_key(&e.to_bits(), |x| x.to_bits())
                .is_err()
            {
                work.raised.push((trigger, TRIGGER_ENTER, e));
            }
        }
        if let Some(mut spec) = world.get_mut::<KitTrigger>(trigger) {
            spec.inside.clear();
            spec.inside.extend_from_slice(&work.now);
        }
    }
    for &(trigger, name, other) in &work.raised {
        events::raise(world, trigger, name, Some(other), None, None);
    }
}
