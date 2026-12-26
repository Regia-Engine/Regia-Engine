// SPDX-License-Identifier: MPL-2.0
//! Kit input (spec 143 § 4.2): which player's actions drive an entity.
//!
//! [`KitInputMap`] marks an entity as a player for the kit (trigger filter `Player`) and names the
//! input actions its [`crate::KitMover3d`] reads: a 2D move axis and a jump button. Each action in
//! [`KitInputMap::mirrored`] is mirrored as a bool under the entity key `input/<action>`, which a
//! rule reads as the condition `Key("entity/input/<action>")` (ADR-15326: `input/` is not a scope of
//! its own). The step system writes [`KitMoveInput`], so a test or an agent can drive a mover by
//! writing that component directly on an entity without a map.

use regia_ai::BbValue;
use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_input::Actions;

use crate::events;

/// Which player's input drives this entity (module docs).
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct KitInputMap {
    /// The local player index the actions are read from.
    pub player: u8,
    /// Off: the entity ignores input (`kit::SetInputEnabled`); its move input reads zero.
    pub enabled: bool,
    /// The 2D axis action that moves the entity (x = right, y = forward).
    pub move_action: String,
    /// The button action that jumps.
    pub jump_action: String,
    /// Actions mirrored as bools under the entity key `input/<action>`.
    pub mirrored: Vec<String>,
}

impl Default for KitInputMap {
    fn default() -> Self {
        Self {
            player: 0,
            enabled: true,
            move_action: "Move".to_string(),
            jump_action: "Jump".to_string(),
            mirrored: Vec::new(),
        }
    }
}

/// The move intent a [`crate::KitMover3d`] reads each step: written from [`KitInputMap`] by the kit,
/// or directly by a test, an agent or the game's own input code.
#[derive(Component, Reflect, Debug, Clone, Copy, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct KitMoveInput {
    /// Move axis: x = right, y = forward, length at most 1.
    pub axis: Vec2,
    /// The jump button was pressed this step.
    pub jump: bool,
}

/// Step system: reads [`Actions`] for every [`KitInputMap`] into [`KitMoveInput`] and mirrors the
/// listed actions into the entity blackboard.
pub(crate) fn kit_input(
    world: &mut World,
    maps: &mut QueryState<(Entity, &KitInputMap)>,
    mut work: Local<InputScratch>,
) {
    let _span = tracing::trace_span!("kit.input").entered();
    if crate::game_flow::paused(world) {
        return;
    }
    let work = &mut *work;
    work.entities.clear();
    work.entities.extend(maps.iter(world).map(|(e, _)| e));
    work.entities.sort_unstable_by_key(|e| e.to_bits());
    for i in 0..work.entities.len() {
        let entity = work.entities[i];
        let Some(map) = world.get::<KitInputMap>(entity) else {
            continue;
        };
        let (axis, jump) = match (map.enabled, world.get_resource::<Actions>()) {
            (true, Some(actions)) => {
                let player = actions.player(map.player);
                let axis = player
                    .states
                    .get(&map.move_action)
                    .map(|s| s.value.truncate())
                    .unwrap_or_default();
                let jump = player
                    .states
                    .get(&map.jump_action)
                    .is_some_and(|s| s.just_pressed());
                (axis.clamp_length_max(1.0), jump)
            }
            _ => (Vec2::ZERO, false),
        };
        let mirrored = map.mirrored.len();
        if let Ok(mut e) = world.get_entity_mut(entity) {
            match e.get_mut::<KitMoveInput>() {
                Some(mut input) => {
                    let next = KitMoveInput { axis, jump };
                    if *input != next {
                        *input = next;
                    }
                }
                None => {
                    e.insert(KitMoveInput { axis, jump });
                }
            }
        }
        for m in 0..mirrored {
            let Some(map) = world.get::<KitInputMap>(entity) else {
                break;
            };
            let Some(action) = map.mirrored.get(m) else {
                break;
            };
            let down = map.enabled
                && world.get_resource::<Actions>().is_some_and(|a| {
                    a.player(map.player)
                        .states
                        .get(action)
                        .is_some_and(|s| s.actuated())
                });
            work.key.clear();
            work.key.push_str("input/");
            work.key.push_str(action);
            events::mirror(world, entity, &work.key, &BbValue::Bool(down));
        }
    }
}

/// Reused buffers of [`kit_input`].
#[derive(Default)]
pub(crate) struct InputScratch {
    entities: Vec<Entity>,
    key: String,
}
