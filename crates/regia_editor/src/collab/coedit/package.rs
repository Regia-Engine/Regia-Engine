// SPDX-License-Identifier: MPL-2.0
//! Packaging a settled local edit as edit-channel requests (spec 127 § 6.4).
//!
//! An edit made outside the edit calls (an Inspector field, a gizmo drag, an Outliner drag and
//! drop, a create or delete menu item, an added or removed component) leaves one undo entry. Its
//! commands map to the channel's GUID-addressed requests, valued as the world holds them now:
//!
//! - a property change → `editor.set_property` per touched field;
//! - a component added → `editor.add_component` with the live value (a replaced component →
//!   `editor.set_property` of the whole component); a component removed →
//!   `editor.remove_component`;
//! - a reparent or an Outliner move → `editor.reparent` to the live parent, plus the whole
//!   `Transform` when the move kept the world pose;
//! - a delete → `editor.delete` of the deleted subtrees' roots;
//! - a spawn of one plain entity → `editor.spawn` with its GUID, name, parent and translation,
//!   then the rest of its transform and each further component of its record;
//! - a group → its commands' requests in order.
//!
//! Anything else (a prefab spawn, a spawn of several records, an undo or redo, a commit of the
//! channel, a command with no mapping) has no plan; the session falls back to a snapshot.

use std::any::TypeId;
use std::collections::HashSet;

use regia_core::id::Guid;
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, TypeRegistration, TypeRegistry};
use regia_scene::components::EditorFolder;
use regia_scene::prelude::{EntityGuid, Transform};
use serde_json::{Value, json};

use super::ecs::AuthoredEntry;
use super::frame::MAX_AFFECTED;
use crate::command::{
    AddComponent, CommandGroup, DespawnEntities, EditorCommand, RemoveComponent, Reparent, SpawnEntities,
    UndoStack, downcast_to, read_property, resolve_entity,
};
use crate::hierarchy_dnd::MoveEntities;
use crate::hierarchy_ops::ReparentEntities;

/// Deepest group nesting a plan follows.
const MAX_DEPTH: usize = 4;

/// Hierarchy components: they change only through `editor.reparent`, never as values (their
/// values hold machine-local entity ids).
const HIERARCHY: [&str; 2] = ["ChildOf", "Children"];

/// The top undo entry as `(method, params)` requests, in apply order. `None` unless the entry is
/// this machine's own edit (not a commit of the channel, no redo branch: an undo is not a new
/// edit, no open transaction) and every command in it maps to requests (at most 256 in all).
pub fn plan(world: &World) -> Option<Vec<(&'static str, Value)>> {
    let stack = world.get_resource::<UndoStack>()?;
    if stack.redo_depth() > 0 || stack.transaction_label().is_some() {
        return None;
    }
    let top = stack.top()?;
    let registry = world.get_resource::<AppTypeRegistry>()?.clone();
    let registry = registry.read();
    let mut planner = Planner {
        world,
        registry: &registry,
        out: Vec::new(),
    };
    planner.command(top, 0)?;
    (!planner.out.is_empty()).then_some(planner.out)
}

struct Planner<'a> {
    world: &'a World,
    registry: &'a TypeRegistry,
    out: Vec<(&'static str, Value)>,
}

impl Planner<'_> {
    fn command(&mut self, command: &dyn EditorCommand, depth: usize) -> Option<()> {
        if command.collab_origin().is_some() || downcast_to::<AuthoredEntry>(command).is_some() {
            return None;
        }
        if let Some(group) = downcast_to::<CommandGroup>(command) {
            if depth >= MAX_DEPTH {
                return None;
            }
            for inner in &group.commands {
                self.command(inner.as_ref(), depth + 1)?;
            }
            return Some(());
        }
        if let Some(spawn) = downcast_to::<SpawnEntities>(command) {
            return self.spawn(spawn);
        }
        if let Some(delete) = downcast_to::<DespawnEntities>(command) {
            return self.delete(delete);
        }
        if let Some(reparent) = downcast_to::<Reparent>(command) {
            let entity = resolve_entity(self.world, reparent.entity)?;
            return self.reparent(entity, reparent.old_parent.is_some(), false);
        }
        if let Some(moves) = downcast_to::<MoveEntities>(command) {
            for step in &moves.moves {
                let entity = resolve_entity(self.world, step.entity)?;
                self.reparent(entity, step.old_parent.is_some(), step.new_local.is_some())?;
            }
            return Some(());
        }
        if let Some(moves) = downcast_to::<ReparentEntities>(command) {
            for step in &moves.moves {
                let entity = step.entity.resolve(self.world)?;
                self.reparent(entity, step.old_parent.is_some(), step.new_local.is_some())?;
            }
            return Some(());
        }
        if let Some(add) = downcast_to::<AddComponent>(command) {
            return self.add(add);
        }
        if let Some(remove) = downcast_to::<RemoveComponent>(command) {
            return self.remove(remove);
        }
        self.properties(command)
    }

    fn push(&mut self, method: &'static str, params: Value) -> Option<()> {
        if self.out.len() >= MAX_AFFECTED {
            return None;
        }
        self.out.push((method, params));
        Some(())
    }

    /// The saved (non-nil) GUID of a live entity.
    fn guid(&self, entity: Entity) -> Option<Guid> {
        self.world
            .get::<EntityGuid>(entity)
            .map(|g| g.0)
            .filter(|g| !g.is_nil())
    }

    fn entity(&self, guid: Guid) -> Option<Entity> {
        let mut query = self.world.try_query::<(Entity, &EntityGuid)>()?;
        query.iter(self.world).find(|(_, g)| g.0 == guid).map(|(e, _)| e)
    }

    /// The component registration `name` (a type path or short path) names, with the short path
    /// the receiving side resolves back to the same type. `None` for an unregistered, ambiguous,
    /// non-component or hierarchy type.
    fn component(&self, name: &str) -> Option<(&TypeRegistration, String)> {
        let registration = self
            .registry
            .get_with_type_path(name)
            .or_else(|| self.registry.get_with_short_type_path(name))
            .or_else(|| regia_core::brand::lookup_type_path(name, |p| self.registry.get_with_type_path(p)))
            .filter(|r| r.data::<ReflectComponent>().is_some())?;
        let short = registration.type_info().type_path_table().short_path();
        if HIERARCHY.contains(&short) {
            return None;
        }
        let back = self.registry.get_with_short_type_path(short)?;
        (back.type_id() == registration.type_id()).then(|| (registration, short.to_string()))
    }

    /// The short path `Transform` goes by on the wire.
    fn transform_short(&self) -> Option<String> {
        let registration = self.registry.get(TypeId::of::<Transform>())?;
        self.component(registration.type_info().type_path())
            .map(|(_, short)| short)
    }

    fn json(&self, value: &dyn PartialReflect) -> Option<Value> {
        serde_json::to_value(regia_ecs::reflect::serde::TypedReflectSerializer::new(
            value,
            self.registry,
        ))
        .ok()
    }

    /// `editor.set_property` of one live field (`path` empty = the whole component).
    fn property(&mut self, entity: Entity, guid: Guid, component: &str, path: &str) -> Option<()> {
        let value = read_property(self.world, entity, component, path).ok()?;
        let value = self.json(value.as_ref())?;
        self.push(
            "editor.set_property",
            json!({ "guid": guid, "component": component, "path": path, "value": value }),
        )
    }

    /// Every touch a property of a saved level entity: one `editor.set_property` each.
    fn properties(&mut self, command: &dyn EditorCommand) -> Option<()> {
        let touched = command.touched();
        if touched.is_empty() {
            return None;
        }
        for touch in touched {
            if touch.document != "level" || touch.asset.is_some() {
                return None;
            }
            let property = touch.property?;
            let entity = resolve_entity(self.world, touch.entity?)?;
            let guid = self.guid(entity)?;
            let (component, path) = property.split_once('.').unwrap_or((property.as_str(), ""));
            if HIERARCHY.contains(&component) {
                return None;
            }
            self.property(entity, guid, component, path)?;
        }
        Some(())
    }

    /// `editor.reparent` to the entity's live parent; with `keep_world`, its whole live
    /// `Transform` too (the move rewrote the local transform to keep the world pose).
    fn reparent(&mut self, entity: Entity, had_parent: bool, keep_world: bool) -> Option<()> {
        let guid = self.guid(entity)?;
        let parent = match self.world.get::<ChildOf>(entity) {
            Some(child_of) => Some(self.guid(child_of.parent())?),
            None => None,
        };
        // The receiving reparent drops a folder from an entity that had or gets a parent; one
        // still here would be dropped there only.
        if self.world.get::<EditorFolder>(entity).is_some() && (had_parent || parent.is_some()) {
            return None;
        }
        self.push("editor.reparent", json!({ "guid": guid, "parent": parent }))?;
        if keep_world {
            let transform = self.transform_short()?;
            self.property(entity, guid, &transform, "")?;
        }
        Some(())
    }

    /// `editor.delete` of the deleted subtrees' roots (records whose parent was not deleted).
    fn delete(&mut self, delete: &DespawnEntities) -> Option<()> {
        let snapshot = delete.snapshot.as_ref()?;
        let deleted: HashSet<Guid> = snapshot.entities.iter().map(|e| e.guid).collect();
        let roots: Vec<Guid> = snapshot
            .entities
            .iter()
            .filter(|e| e.parent.is_none_or(|p| !deleted.contains(&p)))
            .map(|e| e.guid)
            .collect();
        if roots.is_empty() || roots.len() > MAX_AFFECTED || roots.iter().any(|g| g.is_nil()) {
            return None;
        }
        self.push("editor.delete", json!({ "guids": roots }))
    }

    /// One plain record: `editor.spawn` (the receiving spawn sets translation only), the rest of
    /// the live transform, then each further component of the record with its live value.
    fn spawn(&mut self, spawn: &SpawnEntities) -> Option<()> {
        let [record] = spawn.file.entities.as_slice() else {
            return None;
        };
        if record.prefab_instance.is_some() || record.guid.is_nil() {
            return None;
        }
        let name = record.name.clone()?;
        let entity = self.entity(record.guid)?;
        let transform = *self.world.get::<Transform>(entity)?;
        self.push(
            "editor.spawn",
            json!({
                "guid": record.guid,
                "name": name,
                "parent": record.parent,
                "translation": transform.translation.to_array(),
            }),
        )?;
        let transform_id = TypeId::of::<Transform>();
        if transform.rotation != Quat::IDENTITY || transform.scale != Vec3::ONE {
            let short = self.transform_short()?;
            self.property(entity, record.guid, &short, "")?;
        }
        for type_path in record.components.keys() {
            let (registration, short) = self.component(type_path)?;
            if registration.type_id() == transform_id {
                continue;
            }
            let value = read_property(self.world, entity, &short, "").ok()?;
            let value = self.json(value.as_ref())?;
            self.push(
                "editor.add_component",
                json!({ "guid": record.guid, "component": short, "value": value }),
            )?;
        }
        Some(())
    }

    /// `editor.add_component` with the live value; a component that replaced an existing one is
    /// a whole-component `editor.set_property` (the receiving add refuses a present component).
    fn add(&mut self, add: &AddComponent) -> Option<()> {
        let entity = resolve_entity(self.world, add.entity)?;
        let guid = self.guid(entity)?;
        let (_, short) = self.component(&add.component)?;
        if add.previous_live().is_some() {
            return self.property(entity, guid, &short, "");
        }
        let value = read_property(self.world, entity, &short, "").ok()?;
        let value = self.json(value.as_ref())?;
        self.push(
            "editor.add_component",
            json!({ "guid": guid, "component": short, "value": value }),
        )
    }

    /// `editor.remove_component`; removing an absent component changed nothing and sends nothing.
    fn remove(&mut self, remove: &RemoveComponent) -> Option<()> {
        if remove.old.is_none() {
            return Some(());
        }
        let entity = resolve_entity(self.world, remove.entity)?;
        let guid = self.guid(entity)?;
        let (_, short) = self.component(&remove.component)?;
        self.push(
            "editor.remove_component",
            json!({ "guid": guid, "component": short }),
        )
    }
}
