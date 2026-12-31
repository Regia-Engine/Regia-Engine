// SPDX-License-Identifier: MPL-2.0
//! The editor's edit world behind the [`EditWorld`] seam: committed commands become the same
//! `EditorCommand`s a local edit uses, one undo entry per commit, remote entries labeled with
//! their author (spec 127 § 6.1, § 6.5).

use regia_core::id::Guid;
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::std_traits::ReflectDefault;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent};
use regia_scene::format::SceneFile;
use regia_scene::prelude::{EntityGuid, Transform};
use regia_scene::spawn::{SnapshotFilter, SpawnOptions, snapshot_scene, spawn_scene};
use serde::de::DeserializeSeed;
use serde_json::Value;

use super::frame::{Document, EditCommand, SCHEMA_MISMATCH};
use super::{Author, EditWorld, Refusal, TARGET_GONE};
use crate::command::{
    AddComponent, CommandGroup, CommandTouch, DespawnEntities, EditorCommand, RemoveComponent, Reparent,
    SetProperty, SpawnEntities, UndoStack, read_property,
};

/// An undo entry applied from a commit, carrying its author: the Undo History panel shows remote
/// entries as `"<what> — by <author>"`.
pub struct AuthoredEntry {
    /// The author.
    pub author: Author,
    /// The command it wraps.
    pub inner: Box<dyn EditorCommand>,
}

impl EditorCommand for AuthoredEntry {
    fn changes_nothing(&self) -> bool {
        self.inner.changes_nothing()
    }

    fn apply(&mut self, world: &mut World) {
        self.inner.apply(world);
    }

    fn revert(&mut self, world: &mut World) {
        self.inner.revert(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        self.inner.changes_level_state()
    }

    fn touched(&self) -> Vec<CommandTouch> {
        self.inner.touched()
    }

    fn scopes(&self) -> Vec<crate::command::HistoryScope> {
        self.inner.scopes()
    }

    fn description(&self) -> String {
        if self.author.remote {
            format!("{} — by {}", self.inner.description(), self.author.label)
        } else {
            self.inner.description()
        }
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        self.inner.activity_targets()
    }

    fn history_author(&self) -> Option<crate::history_author::HistoryAuthor> {
        if self.author.remote {
            Some(crate::history_author::HistoryAuthor::collaborator(
                self.author.label.clone(),
            ))
        } else {
            None
        }
    }
}

fn schema(message: impl Into<String>) -> Refusal {
    Refusal::new(SCHEMA_MISMATCH, message)
}

/// A validated undo command, plus the `(spawned guid, parent)` to attach after a spawn applied.
type Built = (Box<dyn EditorCommand>, Vec<(Guid, Entity)>);

/// The editor edit world as a co-editing target.
pub struct EcsEditWorld<'w>(pub &'w mut World);

impl EcsEditWorld<'_> {
    fn entity(&mut self, guid: Guid) -> Result<Entity, Refusal> {
        self.0
            .query::<(Entity, &EntityGuid)>()
            .iter(self.0)
            .find(|(_, g)| g.0 == guid)
            .map(|(e, _)| e)
            .ok_or_else(|| {
                Refusal::with_data(
                    TARGET_GONE,
                    format!("entity {guid} does not exist"),
                    serde_json::json!({ "entity": guid }),
                )
            })
    }

    /// A reflected value of the registered type `type_id` from its JSON form.
    fn reflect_value(
        &self,
        registration_of: &dyn PartialReflect,
        value: &Value,
        what: &str,
    ) -> Result<Box<dyn PartialReflect>, Refusal> {
        let registry = self.0.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let info = registration_of
            .get_represented_type_info()
            .ok_or_else(|| schema(format!("{what} has no reflected type")))?;
        let registration = registry
            .get(info.type_id())
            .ok_or_else(|| schema(format!("{what} is not registered")))?;
        regia_ecs::reflect::serde::TypedReflectDeserializer::new(registration, &registry)
            .deserialize(value)
            .map_err(|e| schema(format!("value does not fit {what}: {e}")))
    }

    fn component_value(
        &self,
        component: &str,
        value: Option<&Value>,
    ) -> Result<(String, Box<dyn PartialReflect>), Refusal> {
        let registry = self.0.resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        let registration = registry
            .get_with_short_type_path(component)
            .or_else(|| regia_core::brand::lookup_type_path(component, |p| registry.get_with_type_path(p)))
            .filter(|r| r.data::<ReflectComponent>().is_some())
            .ok_or_else(|| schema(format!("no reflected component `{component}`")))?;
        let short = registration
            .type_info()
            .type_path_table()
            .short_path()
            .to_string();
        let value = match value {
            None | Some(Value::Null) => registration
                .data::<ReflectDefault>()
                .map(|d| d.default().into_partial_reflect())
                .ok_or_else(|| schema(format!("{short} has no reflected default; pass `value`")))?,
            Some(value) => regia_ecs::reflect::serde::TypedReflectDeserializer::new(registration, &registry)
                .deserialize(value)
                .map_err(|e| schema(format!("value does not fit {short}: {e}")))?,
        };
        Ok((short, value))
    }

    fn descendants(&mut self, root: Entity) -> Vec<Entity> {
        let mut out = vec![];
        let mut stack = vec![root];
        while let Some(e) = stack.pop() {
            if let Some(children) = self.0.get::<Children>(e) {
                stack.extend(children.iter());
            }
            out.push(e);
        }
        out
    }

    fn previous_value(&mut self, guid: Guid, component: &str, path: &str) -> Result<Value, Refusal> {
        let entity = self.entity(guid)?;
        let old = read_property(self.0, entity, component, path).map_err(|e| schema(e.to_string()))?;
        let registry = self.0.resource::<AppTypeRegistry>().read();
        serde_json::to_value(regia_ecs::reflect::serde::TypedReflectSerializer::new(
            old.as_ref(),
            &registry,
        ))
        .map_err(|e| schema(e.to_string()))
    }
    fn apply_entry(
        &mut self,
        command: &EditCommand,
        author: &Author,
    ) -> Result<Box<dyn EditorCommand>, Refusal> {
        let (mut built, attach) = self.build(command)?;
        if let Some(spawn) = (&mut *built as &mut dyn std::any::Any).downcast_mut::<SpawnEntities>() {
            let level = crate::level_io::spawn_target_level(self.0);
            spawn
                .try_apply_in_level(self.0, level)
                .map_err(|e| schema(e.to_string()))?;
        } else {
            built.apply(self.0);
        }
        if !attach.is_empty() {
            let mut group = CommandGroup::new(built.description());
            group.push(built);
            for (guid, parent) in attach {
                let child = self.entity(guid)?;
                let mut reparent = Reparent::capture(self.0, child, Some(parent));
                reparent.apply(self.0);
                group.push(Box::new(reparent));
            }
            built = Box::new(group);
        }
        Ok(Box::new(AuthoredEntry {
            author: author.clone(),
            inner: built,
        }))
    }

    /// Validates `command` and builds its undo command without mutating the world. A spawn under a
    /// parent is built in two steps (the reparent captures the spawned entity), so it returns the
    /// parent to attach after the spawn applied.
    fn build(&mut self, command: &EditCommand) -> Result<Built, Refusal> {
        match command {
            EditCommand::Subtrees {
                scene,
                parents,
                created,
                ..
            } => {
                let file = SceneFile::from_ron_str(scene).map_err(|e| schema(e.to_string()))?;
                if created.iter().any(|g| self.exists(*g)) {
                    return Err(schema("A restored GUID already exists."));
                }
                let attach = parents
                    .iter()
                    .map(|(child, parent)| Ok((*child, self.entity(*parent)?)))
                    .collect::<Result<_, Refusal>>()?;
                Ok((
                    Box::new(SpawnEntities {
                        file,
                        spawned_guids: created.clone(),
                        spawned_entities: Vec::new(),
                    }),
                    attach,
                ))
            }
            EditCommand::Spawn {
                guid,
                name,
                parent,
                translation,
            } => {
                if self.entity(*guid).is_ok() {
                    return Err(schema(format!("entity {guid} already exists")));
                }
                let parent = parent.map(|p| self.entity(p)).transpose()?;
                let transform = Transform {
                    translation: Vec3::from_array(*translation),
                    rotation: Quat::IDENTITY,
                    scale: Vec3::ONE,
                };
                let mut spawn = SpawnEntities::new_entity(self.0, *guid, name, transform)
                    .map_err(|e| schema(format!("spawn: {e}")))?;
                // Known spawned guids skip the stamp of the applying machine's current layer set,
                // which differs per machine; a replicated spawn carries its membership as its own
                // `add_component` request.
                spawn.spawned_guids = vec![*guid];
                Ok((Box::new(spawn), parent.map(|p| (*guid, p)).into_iter().collect()))
            }
            EditCommand::SetProperty {
                guid,
                component,
                path,
                value,
            } => {
                let entity = self.entity(*guid)?;
                let old =
                    read_property(self.0, entity, component, path).map_err(|e| schema(e.to_string()))?;
                let new = self.reflect_value(old.as_ref(), value, &format!("{component}.{path}"))?;
                let mut command = SetProperty::capture(self.0, entity, component, path, new)
                    .map_err(|e| schema(e.to_string()))?;
                command.coalesce = false;
                Ok((Box::new(command), vec![]))
            }
            EditCommand::Delete { guids } => {
                let mut entities = Vec::with_capacity(guids.len());
                for guid in guids {
                    let bits = self.entity(*guid)?.to_bits();
                    if !entities.contains(&bits) {
                        entities.push(bits);
                    }
                }
                let delete = DespawnEntities::prepared(self.0, entities).map_err(|err| schema(err.reason))?;
                Ok((Box::new(delete), vec![]))
            }
            EditCommand::Reparent { guid, parent } => {
                let entity = self.entity(*guid)?;
                let parent = parent.map(|p| self.entity(p)).transpose()?;
                if let Some(parent) = parent
                    && self.descendants(entity).contains(&parent)
                {
                    return Err(schema("an entity cannot move under its own subtree"));
                }
                Ok((Box::new(Reparent::capture(self.0, entity, parent)), vec![]))
            }
            EditCommand::AddComponent {
                guid,
                component,
                value,
            } => {
                let entity = self.entity(*guid)?;
                let (short, value) = self.component_value(component, value.as_ref())?;
                if read_property(self.0, entity, &short, "").is_ok() {
                    return Err(schema(format!("entity {guid} already has {short}")));
                }
                let command = AddComponent::capture(self.0, entity, &short, value)
                    .map_err(|e| schema(e.to_string()))?;
                Ok((Box::new(command), vec![]))
            }
            EditCommand::RemoveComponent { guid, component } => {
                let entity = self.entity(*guid)?;
                let command =
                    RemoveComponent::capture(self.0, entity, component).map_err(|e| schema(e.to_string()))?;
                Ok((Box::new(command), vec![]))
            }
        }
    }
}

impl EditWorld for EcsEditWorld<'_> {
    fn exists(&mut self, guid: Guid) -> bool {
        self.entity(guid).is_ok()
    }

    fn targets(&mut self, command: &EditCommand) -> Vec<Guid> {
        let mut targets = command.touched();
        let roots = match command {
            EditCommand::Delete { guids } => guids.as_slice(),
            EditCommand::Reparent { guid, .. } => std::slice::from_ref(guid),
            _ => return targets,
        };
        for guid in roots {
            if let Ok(entity) = self.entity(*guid) {
                targets.extend(parent_guid(self.0, entity));
                if matches!(command, EditCommand::Delete { .. }) {
                    let children = self.descendants(entity);
                    targets.extend(
                        children
                            .into_iter()
                            .filter_map(|e| self.0.get::<EntityGuid>(e).map(|g| g.0)),
                    );
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        targets
    }

    fn duplicate(&mut self, roots: &[Guid], offset: [f32; 3]) -> Result<EditCommand, Refusal> {
        let entities = roots
            .iter()
            .map(|g| self.entity(*g))
            .collect::<Result<Vec<_>, _>>()?;
        let plan = crate::hierarchy_ops::plan_duplicate(self.0, &entities, Vec3::from_array(offset))
            .map_err(|e| schema(e.to_string()))?;
        let parents = plan
            .source_guids
            .iter()
            .zip(&plan.top)
            .filter_map(|(g, e)| Some((*plan.remap.get(g)?, parent_guid(self.0, *e)?)))
            .collect();
        let roots = plan
            .source_guids
            .iter()
            .filter_map(|g| plan.remap.get(g).copied())
            .collect();
        let copies: std::collections::BTreeMap<_, _> = plan.remap.into_iter().collect();
        Ok(EditCommand::Subtrees {
            scene: plan.file.to_ron_string().map_err(|e| schema(e.to_string()))?,
            roots,
            created: copies.values().copied().collect(),
            parents,
            copies,
        })
    }

    fn inverse(&mut self, command: &EditCommand) -> Result<Option<EditCommand>, Refusal> {
        let inverse = match command {
            EditCommand::Subtrees { roots, .. } => EditCommand::Delete { guids: roots.clone() },
            EditCommand::Spawn { guid, .. } => EditCommand::Delete { guids: vec![*guid] },
            EditCommand::SetProperty {
                guid,
                component,
                path,
                ..
            } => EditCommand::SetProperty {
                guid: *guid,
                component: component.clone(),
                path: path.clone(),
                value: self.previous_value(*guid, component, path)?,
            },
            EditCommand::AddComponent { guid, component, .. } => EditCommand::RemoveComponent {
                guid: *guid,
                component: component.clone(),
            },
            EditCommand::RemoveComponent { guid, component } => EditCommand::AddComponent {
                guid: *guid,
                component: component.clone(),
                value: Some(self.previous_value(*guid, component, "")?),
            },
            EditCommand::Reparent { guid, .. } => {
                let entity = self.entity(*guid)?;
                EditCommand::Reparent {
                    guid: *guid,
                    parent: parent_guid(self.0, entity),
                }
            }
            EditCommand::Delete { guids } => {
                let entities = guids
                    .iter()
                    .map(|g| self.entity(*g))
                    .collect::<Result<Vec<_>, _>>()?;
                let bits: Vec<_> = entities.iter().map(|e| e.to_bits()).collect();
                let file = crate::command::subtree_snapshot(self.0, &bits);
                let created = crate::command::record_guids(&file.entities);
                if created.is_empty() {
                    return Err(schema("The subtree could not be serialized."));
                }
                let mut parents = std::collections::BTreeMap::new();
                let mut roots = Vec::new();
                for record in file.entities.iter().filter(|r| r.parent.is_none()) {
                    let entity = self.entity(record.guid)?;
                    roots.push(record.guid);
                    if let Some(parent) = parent_guid(self.0, entity) {
                        parents.insert(record.guid, parent);
                    }
                }
                EditCommand::Subtrees {
                    scene: file.to_ron_string().map_err(|e| schema(e.to_string()))?,
                    roots,
                    created: created.into_iter().collect(),
                    parents,
                    copies: Default::default(),
                }
            }
        };
        Ok(Some(inverse))
    }

    fn apply(&mut self, command: &EditCommand, author: &Author) -> Result<(), Refusal> {
        let built = self.apply_entry(command, author)?;
        crate::undo_agent::push_discrete(self.0, built);
        Ok(())
    }
    fn apply_committed(
        &mut self,
        commit: &super::frame::CommitFrame,
        author: &Author,
    ) -> Result<(), Refusal> {
        let built = self.apply_entry(&commit.command, author)?;
        let origin = crate::command::CollabOrigin {
            author: author.id,
            author_name: author.label.clone(),
            color_slot: (author.id.saturating_sub(1) % 8) as u8,
            remote: author.remote,
            seq: Some(commit.seq),
            request_id: Some(commit.request_id.as_str().into()),
            affected: commit.affected.clone(),
            undoable: true,
        };
        if let Some(mut stack) = self.0.get_resource_mut::<UndoStack>() {
            stack.supersede_collab(commit.author, &commit.affected);
            if let Some(of) = &commit.undo_of {
                stack.mark_collab_non_undoable_of(commit.author, of.as_str());
            }
        }
        crate::undo_agent::push_discrete(
            self.0,
            Box::new(crate::command::CollabCommand::new(built, origin)),
        );
        Ok(())
    }
    fn snapshot(&mut self) -> Result<Value, Refusal> {
        let file = snapshot_scene(self.0, &SnapshotFilter::default())
            .map_err(|e| schema(format!("snapshot: {e}")))?;
        let text = file
            .to_ron_string()
            .map_err(|e| schema(format!("snapshot: {e}")))?;
        Ok(Value::String(text))
    }

    fn restore(&mut self, scene: &Value, document: &Document) -> Result<(), Refusal> {
        let Value::String(text) = scene else {
            return Err(schema("a snapshot scene is RON text"));
        };
        let file = SceneFile::from_ron_str(text).map_err(|e| schema(format!("snapshot: {e}")))?;
        let doomed: Vec<Entity> = self
            .0
            .query_filtered::<Entity, With<EntityGuid>>()
            .iter(self.0)
            .collect();
        for entity in doomed {
            if self.0.get_entity(entity).is_ok() {
                let _ = self.0.despawn(entity);
            }
        }
        spawn_scene(self.0, &file, &SpawnOptions::default()).map_err(|e| schema(format!("snapshot: {e}")))?;
        // Keep `OpenLevel` aligned with the restored document; clear the old file path when the
        // level identity changes so saving cannot overwrite the previous level's file.
        if let Ok(guid) = document.level.parse::<Guid>() {
            let id = regia_scene::prelude::LevelId(guid);
            let same_id = self
                .0
                .get_resource::<crate::level_io::OpenLevel>()
                .is_some_and(|open| open.id == id);
            if !same_id {
                self.0
                    .insert_resource(crate::level_io::OpenLevel { id, path: None });
            }
        }
        // Remote history beyond the buffer is not recoverable (§ 6.6): the undo stack starts over.
        self.0.insert_resource(UndoStack::new());
        Ok(())
    }

    fn digest(&mut self) -> String {
        let text = snapshot_scene(self.0, &SnapshotFilter::default())
            .ok()
            .and_then(|file| file.to_ron_string().ok())
            .unwrap_or_default();
        blake3::hash(text.as_bytes()).to_hex().to_string()
    }
}

/// Whether `entity` is parented (used by tests and the panel).
#[must_use]
pub fn parent_guid(world: &World, entity: Entity) -> Option<Guid> {
    let parent = world.get::<ChildOf>(entity)?.parent();
    world.get::<EntityGuid>(parent).map(|g| g.0)
}
