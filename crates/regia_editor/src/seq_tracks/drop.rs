// SPDX-License-Identifier: MPL-2.0
//! Binding by drag and drop: an Outliner entity or a Content Browser prefab dropped on the
//! sequence timeline becomes a binding with a transform track (position, rotation and scale)
//! keyed at the drop time, as one undo entry.
//!
//! The drop is checked with [`crate::dnd::drop_verdict`] (target
//! [`DropTarget::SequenceTimeline`]), so the timeline, the agent method `editor.seq_drop` and the
//! other drop targets refuse the same payloads with the same codes. An entity the player already
//! binds is not bound twice: its existing binding is keyed at the drop time. A prefab becomes a
//! spawnable that appears at the drop time; its keys hold the identity transform, the pose the
//! prefab's root spawns with.

use super::{
    BindingSource, EditError, Entity, EntityGuid, KeyChannel, RpcError, SeqCurvePanel, Spawnable, Value,
    WrittenKey, author, bindings_of, json, number, player_of, property_suffix, push, read_property, refuse,
    rpc, text, tracks, with_panel,
};
use crate::dnd::{ContentDrag, DropAction, DropPayload, DropTarget, drop_verdict, kind_of_path};
use regia_ecs::prelude::World;
use regia_framework::sequencer::{Binding, ChannelValue, SequenceBindings, SequencePlayer};

/// The undo label of a drop.
pub(super) const DROP_LABEL: &str = "Bind dropped item";

/// What was dropped on the timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DroppedItem {
    /// A scene entity (an Outliner row).
    Entity(Entity),
    /// A project-relative `.prefab.ron` or `.variant.ron` path (a Content Browser item): the
    /// player spawns it.
    Prefab(String),
}

/// What a drop bound and keyed.
#[derive(Clone, Debug, PartialEq)]
pub struct DropBound {
    /// The binding the keys target.
    pub binding: String,
    /// `true` when the drop added the binding (`false`: the entity was already bound).
    pub created: bool,
    /// `true` for a prefab spawnable.
    pub spawnable: bool,
    /// The drop time, seconds.
    pub time: f32,
    /// The three transform keys, position first.
    pub keys: Vec<WrittenKey>,
}

/// `base`, or `base2`, `base3`, ... the first that `taken` refuses; an empty `base` is `item`.
#[must_use]
pub fn unique_binding_name(base: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = if base.is_empty() { "item" } else { base };
    if !taken(base) {
        return base.to_string();
    }
    (2u32..)
        .map(|n| format!("{base}{n}"))
        .find(|name| !taken(name))
        .unwrap_or_else(|| base.to_string())
}

/// The binding name a prefab path suggests: its file name without the `.prefab.ron` or
/// `.variant.ron` extension.
#[must_use]
pub fn prefab_binding_base(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file
        .strip_suffix(".prefab.ron")
        .or_else(|| file.strip_suffix(".variant.ron"))
        .unwrap_or(file);
    stem.to_string()
}

/// The binding name an entity suggests: its `Name`, else `entity<index>`.
fn entity_binding_base(world: &World, entity: Entity) -> String {
    world
        .get::<regia_scene::components::Name>(entity)
        .map(|n| n.as_str().to_string())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("entity{}", entity.index()))
}

/// The drop verdict as an authoring error (the `drop_*` codes of [`crate::dnd`]): the timeline
/// shows the refusal while the item hovers it.
pub fn check_drop(world: &World, item: &DroppedItem) -> Result<(), EditError> {
    let verdict = match item {
        DroppedItem::Entity(entity) => {
            drop_verdict(world, DropTarget::SequenceTimeline, DropPayload::Entity(*entity))
        }
        DroppedItem::Prefab(path) => {
            let drag = ContentDrag {
                path: path.clone(),
                kind: kind_of_path(path),
            };
            drop_verdict(world, DropTarget::SequenceTimeline, DropPayload::Asset(&drag))
        }
    };
    match verdict {
        Ok(DropAction::UseEntity(_) | DropAction::Spawn(_)) => Ok(()),
        Ok(_) => refuse(
            "drop_incompatible_payload",
            "the timeline cannot use the dragged item",
        ),
        Err(e) => {
            let code = match e.code.as_str() {
                "drop_entity_not_found" => "drop_entity_not_found",
                "drop_asset_filter" => "drop_asset_filter",
                _ => "drop_incompatible_payload",
            };
            refuse(code, e.message)
        }
    }
}

/// Binds `item` in the panel's player and keys its transform at `time`, as one undo entry.
/// Codes: `seq_curve_no_player`, `seq_drop_bad_time` (negative or not finite), the drop codes
/// (`drop_entity_not_found`, `drop_asset_filter`, `drop_incompatible_payload`),
/// `seq_key_unreadable`, and the codes of `tracks::key_property` and `tracks::add_spawnable`.
pub fn bind_dropped(
    world: &mut World,
    panel: &mut SeqCurvePanel,
    item: DroppedItem,
    time: f32,
) -> Result<DropBound, EditError> {
    if !time.is_finite() || time < 0.0 {
        return refuse(
            "seq_drop_bad_time",
            format!("drop time {time} must be zero or more"),
        );
    }
    check_drop(world, &item)?;
    let Some(player) = player_of(world, panel) else {
        return refuse("seq_curve_no_player", "no sequence player exists");
    };
    let transform = KeyChannel::Transform.properties();
    let (existing, base, source, values) = match &item {
        DroppedItem::Entity(entity) => {
            let existing = bindings_of(world, player, *entity).into_iter().next();
            let mut values = Vec::new();
            for property in &transform {
                values.push(read_property(world, *entity, property)?);
            }
            let source = BindingSource::Entity(*entity);
            (existing, entity_binding_base(world, *entity), source, values)
        }
        DroppedItem::Prefab(path) => {
            let values = vec![
                ChannelValue::Vec3([0.0; 3]),
                ChannelValue::Vec3([0.0; 3]),
                ChannelValue::Vec3([1.0; 3]),
            ];
            let source = BindingSource::Spawnable(Spawnable::new(String::new(), path.clone(), time));
            (None, prefab_binding_base(path), source, values)
        }
    };
    let binding_of = |entity: Entity| match world.get::<EntityGuid>(entity) {
        Some(guid) => Binding::Guid(guid.0),
        None => Binding::Entity(entity),
    };
    let entity_binding = match &source {
        BindingSource::Entity(entity) => Some(binding_of(*entity)),
        _ => None,
    };
    let spawnable = matches!(source, BindingSource::Spawnable(_));
    let ((binding, keys), command) = author(world, panel, DROP_LABEL, |seq, table| {
        let binding = match existing.clone() {
            Some(name) => name,
            None => {
                let name = unique_binding_name(&base, |name| {
                    table.as_ref().is_some_and(|t| t.get(name).is_some())
                        || seq.spawnables.iter().any(|s| s.binding == name)
                });
                match (source, entity_binding) {
                    (BindingSource::Spawnable(mut spawn), _) => {
                        spawn.binding.clone_from(&name);
                        tracks::add_spawnable(seq, spawn)?;
                    }
                    (_, Some(bound)) => {
                        table
                            .get_or_insert_with(SequenceBindings::default)
                            .bind(&name, bound);
                    }
                    (_, None) => return refuse("drop_incompatible_payload", "nothing to bind"),
                }
                name
            }
        };
        let mut keys = Vec::new();
        for (property, value) in transform.iter().zip(values) {
            let name = format!("{binding}.{}", property_suffix(property));
            let (track, _, created) = tracks::key_property(seq, &binding, property, &name, time, value)?;
            keys.push(WrittenKey {
                track: seq.tracks[track].name.clone(),
                property: property.clone(),
                time,
                value,
                created,
            });
        }
        Ok((binding, keys))
    })?;
    push(world, command);
    if let Some(first) = keys.first()
        && let Some(index) = world
            .get::<SequencePlayer>(player)
            .and_then(|p| p.sequence().tracks.iter().position(|t| t.name == first.track))
    {
        panel.track = index;
        panel.selected = None;
    }
    Ok(DropBound {
        binding,
        created: existing.is_none(),
        spawnable,
        time,
        keys,
    })
}

/// `editor.seq_drop`: what the timeline does when an Outliner entity (`entity`) or a Content
/// Browser prefab (`prefab`) is dropped on it at `time` (default: the playhead).
pub(super) fn seq_drop(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = params.get("entity").filter(|v| !v.is_null());
    let prefab = text(params, "prefab").filter(|s| !s.is_empty());
    let item = match (entity, prefab) {
        (Some(bits), None) => {
            let bits = bits
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("`entity` must be an entity id (u64)"))?;
            DroppedItem::Entity(crate::command::entity_from_bits(bits).ok_or_else(|| {
                rpc(EditError {
                    code: "drop_entity_not_found",
                    message: format!("entity {bits} does not exist"),
                })
            })?)
        }
        (None, Some(path)) => DroppedItem::Prefab(path.to_string()),
        _ => {
            return Err(RpcError::invalid_params(
                "give exactly one of `entity` (an Outliner entity) or `prefab` (a .prefab.ron path)",
            ));
        }
    };
    with_panel(world, params, |world, panel| {
        let time = match number(params, "time")? {
            Some(t) => t,
            None => player_of(world, panel)
                .and_then(|p| world.get::<SequencePlayer>(p))
                .map_or(0.0, |p| p.time() as f32),
        };
        let bound = bind_dropped(world, panel, item, time).map_err(rpc)?;
        Ok(json!({
            "binding": bound.binding,
            "created": bound.created,
            "spawnable": bound.spawnable,
            "time": bound.time,
            "track": panel.track,
            "keys": bound.keys.iter().map(|k| json!({
                "track": k.track,
                "property": k.property,
                "time": k.time,
                "created": k.created,
            })).collect::<Vec<_>>(),
        }))
    })
}
