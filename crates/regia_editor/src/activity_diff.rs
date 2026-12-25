// SPDX-License-Identifier: MPL-2.0
//! Before/after state for one activity row (`editor.activity_diff`).
//!
//! The snapshot is JSON captured while the undo command and the type registry are both
//! available. It stays in process memory with the activity journal. The audit file is unchanged.
//! `editor.undo_to` remains linear: this view names that method and does not undo.

use crate::command::{
    AddComponent, AssetRewrite, CommandGroup, DespawnEntities, EditorCommand, RemoveComponent, Reparent,
    SetProperty, SetTransform, SpawnEntities, SpawnedRoots, TransformGesture, UndoStack, downcast_to,
};
use crate::viewport_agent::Handler;
use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::review::{ChangeStatus, StagedChange};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_ecs::reflect::serde::TypedReflectSerializer;
use regia_ecs::reflect::{PartialReflect, TypeRegistry};
use regia_scene::prelude::{SceneFile, Transform};
use serde_json::{Value, json};

const DEFAULT_MAX_VALUES: u64 = 200;

/// How many later applied undo entries `editor.undo_to` of this row would also undo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LaterUndo {
    /// The row is the newest applied entry.
    Only,
    /// This many applied entries sit after the row.
    Later(u64),
    /// The row is not on the applied side.
    Unapplied,
}

/// Captured before/after state for one activity sequence.
#[derive(Clone, Debug, Default)]
pub(crate) struct Snap {
    entities: Vec<EntitySnap>,
    assets: Vec<AssetSnap>,
}

impl Snap {
    /// No entity change and no asset rewrite.
    pub(crate) fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.assets.is_empty()
    }
}

#[derive(Clone, Debug)]
struct EntitySnap {
    id: u64,
    name: String,
    change: &'static str,
    fields: Vec<FieldSnap>,
    parents: Option<(Option<u64>, Option<u64>)>,
}

#[derive(Clone, Debug)]
struct FieldSnap {
    component: String,
    path: String,
    before: Value,
    after: Value,
}

#[derive(Clone, Debug)]
enum AssetSnap {
    Text {
        path: String,
        before: Option<String>,
        after: String,
    },
    Binary {
        path: String,
        bytes_before: u64,
        bytes_after: u64,
    },
}

/// `editor.activity_diff` and its parameter contract.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.activity_diff",
            tool: "editor_activity_diff",
            description: "Before and after state of one activity row applied outside staged review.",
            params: &[
                ParamSchema {
                    name: "seq",
                    kind: "number",
                    required: true,
                    description: "Activity sequence from editor.activity.",
                },
                ParamSchema {
                    name: "max_values",
                    kind: "number",
                    required: false,
                    description: "Maximum field rows (default 200). Further fields set truncated.",
                },
            ],
            result: "{seq, method, who, entities: [{id, name, change, fields: [{component, path, before, after}], parent_before?, parent_after?}], assets: [{path, diff} | {path, bytes_before, bytes_after}], truncated}",
            mutating: false,
            permission: Permission::Read,
        },
        activity_diff as Handler,
    )]
}

/// Reads one activity row's stored before/after state.
pub(crate) fn activity_diff(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let seq = params
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or_else(|| params_error("seq must be an unsigned integer"))?;
    let max_values = match params.get("max_values") {
        None => DEFAULT_MAX_VALUES,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| params_error("max_values must be an unsigned integer"))?,
    };
    crate::activity_panel::ensure_diffs(world);
    let Some(hit) = crate::activity_panel::find_activity(world, seq) else {
        return Err(RpcError::new(
            NOT_FOUND,
            "activity_not_found",
            format!("no activity row {seq}"),
            "Pass a seq from editor.activity; folded-out rows are gone",
        ));
    };
    let Some(snap) = hit.snap.filter(|snap| hit.has_diff && !snap.is_empty()) else {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "activity_no_diff",
            format!("activity row {seq} has no before/after state"),
            "Read calls, refused calls, and rows from an earlier process have no diff",
        ));
    };
    Ok(render(world, seq, &hit.method, &hit.who, &snap, max_values))
}

/// Whether `editor.undo_to` of this row undoes only it, later rows too, or cannot see it.
pub(crate) fn later_undo(world: &World, seq: u64) -> LaterUndo {
    let Some(id) = crate::activity_panel::find_activity(world, seq).and_then(|hit| hit.undo_id) else {
        return LaterUndo::Unapplied;
    };
    match world
        .get_resource::<UndoStack>()
        .and_then(|stack| stack.later_applied(id))
    {
        Some(0) => LaterUndo::Only,
        Some(count) => LaterUndo::Later(count),
        None => LaterUndo::Unapplied,
    }
}

/// Walks `command` into entity changes and asset rewrites.
pub(crate) fn capture(world: &World, registry: &TypeRegistry, command: &dyn EditorCommand) -> Snap {
    let mut snap = Snap::default();
    walk(&mut snap, world, registry, command);
    snap
}

fn walk(snap: &mut Snap, world: &World, registry: &TypeRegistry, command: &dyn EditorCommand) {
    if let Some(group) = downcast_to::<CommandGroup>(command) {
        for child in &group.commands {
            walk(snap, world, registry, child.as_ref());
        }
        return;
    }
    if let Some(batch) = downcast_to::<crate::hierarchy_ops::CommandBatch>(command) {
        for child in &batch.commands {
            walk(snap, world, registry, child.as_ref());
        }
        return;
    }
    if let Some(gizmo) = downcast_to::<crate::viewport_ops::GizmoEdit>(command) {
        if let Some(duplicate) = &gizmo.duplicate {
            walk(snap, world, registry, duplicate.as_ref());
        }
        for (bits, before, after) in &gizmo.entries {
            push_transform(snap, world, registry, *bits, before, after);
        }
        return;
    }
    if let Some(edit) = downcast_to::<SetProperty>(command) {
        snap.entities.push(entity(
            world,
            edit.entity,
            "modified",
            vec![FieldSnap {
                component: edit.component.clone(),
                path: edit.path.clone(),
                before: reflect_json(edit.old.as_ref(), registry),
                after: reflect_json(edit.new.as_ref(), registry),
            }],
            None,
        ));
        return;
    }
    if let Some(edit) = downcast_to::<SetTransform>(command) {
        push_transform(snap, world, registry, edit.entity, &edit.old, &edit.new);
        return;
    }
    if let Some(edit) = downcast_to::<TransformGesture>(command) {
        push_transform(snap, world, registry, edit.0.entity, &edit.0.old, &edit.0.new);
        return;
    }
    if let Some(edit) = downcast_to::<Reparent>(command) {
        snap.entities.push(entity(
            world,
            edit.entity,
            "reparented",
            Vec::new(),
            Some((edit.old_parent, edit.new_parent)),
        ));
        return;
    }
    if let Some(edit) = downcast_to::<crate::hierarchy_ops::ReparentEntities>(command) {
        for movement in &edit.moves {
            snap.entities.push(entity(
                world,
                movement.entity.bits,
                "reparented",
                Vec::new(),
                Some((
                    movement.old_parent.as_ref().map(|parent| parent.bits),
                    movement.new_parent.as_ref().map(|parent| parent.bits),
                )),
            ));
        }
        return;
    }
    if let Some(edit) = downcast_to::<SpawnedRoots>(command) {
        let names = edit.snapshot.as_ref().map(root_names).unwrap_or_default();
        push_life(snap, world, &edit.entities, &names, "spawned");
        return;
    }
    if let Some(edit) = downcast_to::<SpawnEntities>(command) {
        let names = root_names(&edit.file);
        push_life(snap, world, &edit.spawned_entities, &names, "spawned");
        return;
    }
    if let Some(edit) = downcast_to::<DespawnEntities>(command) {
        let names = edit.snapshot.as_ref().map(root_names).unwrap_or_default();
        push_life(snap, world, &edit.entities, &names, "despawned");
        return;
    }
    if let Some(edit) = downcast_to::<AddComponent>(command) {
        let before = edit
            .previous
            .as_ref()
            .map(|value| reflect_json(value.as_ref(), registry))
            .unwrap_or(Value::Null);
        snap.entities.push(entity(
            world,
            edit.entity,
            "modified",
            vec![FieldSnap {
                component: edit.component.clone(),
                path: String::new(),
                before,
                after: reflect_json(edit.value.as_ref(), registry),
            }],
            None,
        ));
        return;
    }
    if let Some(edit) = downcast_to::<RemoveComponent>(command) {
        let before = edit
            .old
            .as_ref()
            .map(|value| reflect_json(value.as_ref(), registry))
            .unwrap_or(Value::Null);
        snap.entities.push(entity(
            world,
            edit.entity,
            "modified",
            vec![FieldSnap {
                component: edit.component.clone(),
                path: String::new(),
                before,
                after: Value::Null,
            }],
            None,
        ));
        return;
    }
    if let Some(rewrite) = command.asset_rewrite() {
        push_asset(snap, rewrite);
    }
}

fn push_life(snap: &mut Snap, world: &World, ids: &[u64], names: &[String], change: &'static str) {
    for (index, id) in ids.iter().copied().enumerate() {
        let stored = names.get(index).map(String::as_str).unwrap_or("");
        let name = if stored.is_empty() {
            live_name(world, id)
        } else {
            stored.to_owned()
        };
        snap.entities.push(EntitySnap {
            id,
            name,
            change,
            fields: Vec::new(),
            parents: None,
        });
    }
}

fn push_transform(
    snap: &mut Snap,
    world: &World,
    registry: &TypeRegistry,
    id: u64,
    before: &Transform,
    after: &Transform,
) {
    let mut fields = Vec::new();
    if before.translation != after.translation {
        fields.push(FieldSnap {
            component: "Transform".to_owned(),
            path: "translation".to_owned(),
            before: reflect_json(before.translation.as_partial_reflect(), registry),
            after: reflect_json(after.translation.as_partial_reflect(), registry),
        });
    }
    if before.rotation != after.rotation {
        fields.push(FieldSnap {
            component: "Transform".to_owned(),
            path: "rotation".to_owned(),
            before: reflect_json(before.rotation.as_partial_reflect(), registry),
            after: reflect_json(after.rotation.as_partial_reflect(), registry),
        });
    }
    if before.scale != after.scale {
        fields.push(FieldSnap {
            component: "Transform".to_owned(),
            path: "scale".to_owned(),
            before: reflect_json(before.scale.as_partial_reflect(), registry),
            after: reflect_json(after.scale.as_partial_reflect(), registry),
        });
    }
    if fields.is_empty() {
        return;
    }
    snap.entities.push(entity(world, id, "modified", fields, None));
}

fn push_asset(snap: &mut Snap, rewrite: AssetRewrite) {
    let path = rewrite.path;
    match (rewrite.before_text, rewrite.after_text) {
        (None, None) => snap.assets.push(AssetSnap::Binary {
            path,
            bytes_before: rewrite.bytes_before,
            bytes_after: rewrite.bytes_after,
        }),
        (before, after) => snap.assets.push(AssetSnap::Text {
            path,
            before,
            after: after.unwrap_or_default(),
        }),
    }
}

fn entity(
    world: &World,
    id: u64,
    change: &'static str,
    fields: Vec<FieldSnap>,
    parents: Option<(Option<u64>, Option<u64>)>,
) -> EntitySnap {
    EntitySnap {
        id,
        name: live_name(world, id),
        change,
        fields,
        parents,
    }
}

fn root_names(file: &SceneFile) -> Vec<String> {
    let roots: Vec<String> = file
        .entities
        .iter()
        .filter(|record| record.parent.is_none())
        .map(|record| record.name.clone().unwrap_or_default())
        .collect();
    if roots.is_empty() {
        file.entities
            .iter()
            .map(|record| record.name.clone().unwrap_or_default())
            .collect()
    } else {
        roots
    }
}

fn live_name(world: &World, bits: u64) -> String {
    let Some(entity) = crate::command::resolve_entity(world, bits) else {
        return String::new();
    };
    world
        .get::<regia_scene::prelude::Name>(entity)
        .map(|name| name.as_str().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
}

fn reflect_json(value: &dyn PartialReflect, registry: &TypeRegistry) -> Value {
    serde_json::to_value(TypedReflectSerializer::new(value, registry)).unwrap_or(Value::Null)
}

fn render(world: &World, seq: u64, method: &str, who: &str, snap: &Snap, max_values: u64) -> Value {
    let mut budget = max_values;
    let mut truncated = false;
    let mut entities = Vec::with_capacity(snap.entities.len());
    for record in &snap.entities {
        let mut fields = Vec::new();
        for field in &record.fields {
            if budget == 0 {
                truncated = true;
                break;
            }
            budget -= 1;
            fields.push(json!({
                "component": field.component,
                "path": field.path,
                "before": field.before,
                "after": field.after,
            }));
        }
        if fields.len() < record.fields.len() {
            truncated = true;
        }
        let name = if record.name.is_empty() {
            live_name(world, record.id)
        } else {
            record.name.clone()
        };
        let mut row = json!({
            "id": record.id,
            "name": name,
            "change": record.change,
            "fields": fields,
        });
        if record.change == "reparented"
            && let Some((before, after)) = record.parents
        {
            row["parent_before"] = json!(before);
            row["parent_after"] = json!(after);
        }
        entities.push(row);
    }
    let assets: Vec<Value> = snap
        .assets
        .iter()
        .map(|asset| match asset {
            AssetSnap::Text { path, before, after } => {
                let staged = staged_text(path, before.clone(), after.clone());
                json!({
                    "path": path,
                    "diff": regia_agent::review::change_diff(&staged),
                })
            }
            AssetSnap::Binary {
                path,
                bytes_before,
                bytes_after,
            } => json!({
                "path": path,
                "bytes_before": bytes_before,
                "bytes_after": bytes_after,
            }),
        })
        .collect();
    json!({
        "seq": seq,
        "method": method,
        "who": who,
        "entities": entities,
        "assets": assets,
        "truncated": truncated,
    })
}

fn staged_text(path: &str, before: Option<String>, after: String) -> StagedChange {
    StagedChange {
        id: 0,
        set: 0,
        path: path.to_owned(),
        before,
        after,
        reason: String::new(),
        title: String::new(),
        client: String::new(),
        session: String::new(),
        model: String::new(),
        images: Default::default(),
        created_ms: 0,
        status: ChangeStatus::Pending,
        decided_ms: None,
        decided_by: None,
        note: None,
        added: 0,
        removed: 0,
        texts_dropped: false,
        golden: None,
    }
}

fn params_error(message: &str) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "activity_diff_params",
        message,
        "Pass seq as an unsigned integer and, optionally, max_values as an unsigned integer",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_notes::acceptance::Agent;
    use serde_json::json;

    fn transform_spawn() -> Value {
        json!({
            "translation": [0.0, 0.0, 0.0],
            "rotation": [0.0, 0.0, 0.0, 1.0],
            "scale": [1.0, 1.0, 1.0]
        })
    }

    fn seq_of(agent: &mut Agent, method: &str) -> u64 {
        let rows = agent.call("editor.activity", json!({}));
        rows["entries"]
            .as_array()
            .expect("rows")
            .iter()
            .rev()
            .find(|row| row["method"] == method)
            .unwrap_or_else(|| panic!("no {method} row"))["seq"]
            .as_u64()
            .expect("seq")
    }

    #[test]
    fn scene_edits_report_field_and_change_kind() {
        let mut agent = Agent::new();
        let door = agent.call(
            "scene.spawn",
            json!({"name": "Door", "components": {"Transform": transform_spawn()}}),
        )["entity"]
            .as_u64()
            .expect("door");
        agent.call(
            "scene.set_property",
            json!({"entity": door, "component": "Transform", "path": "translation.y", "value": 3.0}),
        );
        let seq = seq_of(&mut agent, "scene.set_property");
        let diff = agent.call("editor.activity_diff", json!({"seq": seq}));
        let field = &diff["entities"][0]["fields"][0];
        assert_eq!(diff["entities"][0]["change"], "modified");
        assert_eq!(field["component"], "Transform");
        assert_eq!(field["path"], "translation.y");
        assert_ne!(field["before"], field["after"]);
        assert_eq!(diff["truncated"], false);

        let spawn_seq = seq_of(&mut agent, "scene.spawn");
        let spawned = agent.call("editor.activity_diff", json!({"seq": spawn_seq}));
        assert_eq!(spawned["entities"][0]["change"], "spawned");
        assert_eq!(spawned["entities"][0]["name"], "Door");
        assert_eq!(spawned["entities"][0]["id"], door);

        let parent = agent.call(
            "scene.spawn",
            json!({"name": "Room", "components": {"Transform": transform_spawn()}}),
        )["entity"]
            .as_u64()
            .expect("room");
        agent.call("scene.reparent", json!({"entity": door, "parent": parent}));
        let reparent_seq = seq_of(&mut agent, "scene.reparent");
        let reparent = agent.call("editor.activity_diff", json!({"seq": reparent_seq}));
        assert_eq!(reparent["entities"][0]["change"], "reparented");
        assert_eq!(reparent["entities"][0]["parent_before"], Value::Null);
        assert_eq!(reparent["entities"][0]["parent_after"], parent);

        agent.call("scene.despawn", json!({"entity": door}));
        let despawn_seq = seq_of(&mut agent, "scene.despawn");
        let despawned = agent.call("editor.activity_diff", json!({"seq": despawn_seq}));
        assert_eq!(despawned["entities"][0]["change"], "despawned");
        assert_eq!(despawned["entities"][0]["name"], "Door");

        agent.call(
            "scene.remove_component",
            json!({"entity": parent, "component": "Transform"}),
        );
        let remove_seq = seq_of(&mut agent, "scene.remove_component");
        let removed = agent.call("editor.activity_diff", json!({"seq": remove_seq}));
        assert_eq!(removed["entities"][0]["change"], "modified");
        assert_eq!(removed["entities"][0]["fields"][0]["after"], Value::Null);
        assert_ne!(removed["entities"][0]["fields"][0]["before"], Value::Null);

        agent.call(
            "scene.add_component",
            json!({"entity": parent, "component": "Transform", "value": transform_spawn()}),
        );
        let add_seq = seq_of(&mut agent, "scene.add_component");
        let added = agent.call("editor.activity_diff", json!({"seq": add_seq}));
        assert_eq!(added["entities"][0]["change"], "modified");
        assert_eq!(added["entities"][0]["fields"][0]["before"], Value::Null);
        assert_ne!(added["entities"][0]["fields"][0]["after"], Value::Null);
    }

    #[test]
    fn apply_edits_keeps_the_later_row_after_undo_to() {
        let mut agent = Agent::new();
        let door = agent.call(
            "scene.spawn",
            json!({"name": "Door", "components": {"Transform": transform_spawn()}}),
        )["entity"]
            .as_u64()
            .expect("door");
        let key = agent.call(
            "scene.spawn",
            json!({"name": "Key", "components": {"Transform": transform_spawn()}}),
        )["entity"]
            .as_u64()
            .expect("key");
        agent.call(
            "scene.apply_edits",
            json!({"edits": [
                {"op": "set_property", "entity": door, "component": "Transform", "path": "translation.y", "value": 4.0},
                {"op": "spawn", "name": "Lamp"},
                {"op": "reparent", "entity": key, "parent": door}
            ]}),
        );
        let batch_seq = seq_of(&mut agent, "scene.apply_edits");
        let batch = agent.call("editor.activity_diff", json!({"seq": batch_seq}));
        let changes: Vec<&str> = batch["entities"]
            .as_array()
            .expect("entities")
            .iter()
            .filter_map(|row| row["change"].as_str())
            .collect();
        assert_eq!(changes, ["modified", "spawned", "reparented"]);
        let lamp = batch["entities"]
            .as_array()
            .expect("entities")
            .iter()
            .find(|row| row["change"] == "spawned")
            .expect("spawn");
        assert_eq!(lamp["name"], "Lamp");

        agent.call(
            "scene.set_property",
            json!({"entity": door, "component": "Transform", "path": "translation.y", "value": 9.0}),
        );
        let later = seq_of(&mut agent, "scene.set_property");
        let history = agent.call("editor.history", json!({}));
        let entry = history["entries"]
            .as_array()
            .expect("history")
            .iter()
            .rev()
            .find(|row| row["description"] == "Scene edits" && row["applied"].as_bool() == Some(true))
            .expect("scene edits")["entry"]
            .as_u64()
            .expect("entry");
        agent.call("editor.undo_to", json!({"entry": entry}));
        let again = agent.call("editor.activity_diff", json!({"seq": later}));
        assert_eq!(again["entities"][0]["fields"][0]["path"], "translation.y");
        assert_ne!(
            again["entities"][0]["fields"][0]["before"],
            again["entities"][0]["fields"][0]["after"]
        );
        assert_eq!(again["truncated"], false);
    }

    #[test]
    fn asset_text_matches_review_diff_and_binary_reports_lengths() {
        let mut agent = Agent::new();
        let root = agent
            .app
            .world()
            .resource::<regia_agent::AgentSettings>()
            .project_dir
            .clone()
            .expect("project");
        let path = root.join("assets/hud.txt");
        std::fs::write(&path, "alpha\n").expect("before");
        let proposed = agent.call(
            "review.propose",
            json!({
                "changes": [{"path": "assets/hud.txt", "text": "beta\n"}],
                "reason": "Retitle the readout"
            }),
        );
        let id = proposed["changes"][0]["id"].as_u64().expect("change id");
        let staged = agent.call("review.diff", json!({"id": id}));
        let world = agent.app.world_mut();
        world.resource_mut::<UndoStack>().push(Box::new(TextRewrite {
            path: "assets/hud.txt".to_owned(),
            before: "alpha\n".to_owned(),
            after: "beta\n".to_owned(),
            binary: false,
        }));
        let seq = seq_of(&mut agent, "edit: Edit assets/hud.txt");
        let diff = agent.call("editor.activity_diff", json!({"seq": seq}));
        assert_eq!(diff["assets"][0]["diff"], staged["diff"]);
        assert!(diff["assets"][0].get("bytes_before").is_none());

        let world = agent.app.world_mut();
        world.resource_mut::<UndoStack>().push(Box::new(TextRewrite {
            path: "assets/hud.bin".to_owned(),
            before: String::new(),
            after: String::new(),
            binary: true,
        }));
        let binary_seq = seq_of(&mut agent, "edit: Edit assets/hud.bin");
        let binary = agent.call("editor.activity_diff", json!({"seq": binary_seq}));
        assert_eq!(binary["assets"][0]["bytes_before"], 4);
        assert_eq!(binary["assets"][0]["bytes_after"], 9);
        assert!(binary["assets"][0].get("diff").is_none());
    }

    #[test]
    fn read_rows_unknown_seq_and_field_cap() {
        let mut agent = Agent::with_history(
            "{\"method\":\"editor.spawn\",\"client\":\"Earlier\",\"unix_ms\":1,\"outcome\":\"ok\"}\n",
        );
        let door = agent.call(
            "scene.spawn",
            json!({"name": "Door", "components": {"Transform": transform_spawn()}}),
        )["entity"]
            .as_u64()
            .expect("door");
        agent.call("scene.get_entity", json!({"entity": door}));
        let rows = agent.call("editor.activity", json!({}));
        let read = rows["entries"]
            .as_array()
            .expect("rows")
            .iter()
            .rev()
            .find(|row| row["method"] == "scene.get_entity")
            .expect("read row");
        assert_eq!(read["has_diff"], false);
        let error = agent
            .try_call("editor.activity_diff", json!({"seq": read["seq"]}))
            .expect_err("no diff");
        assert_eq!(error.data.expect("data")["code"], "activity_no_diff");
        let history = rows["entries"]
            .as_array()
            .expect("rows")
            .iter()
            .find(|row| row["who"] == "Earlier")
            .expect("audit row");
        assert_eq!(history["has_diff"], false);

        agent.call(
            "scene.set_property",
            json!({"entity": door, "component": "Transform", "path": "translation.y", "value": 2.0}),
        );
        let seq = seq_of(&mut agent, "scene.set_property");
        let capped = agent.call("editor.activity_diff", json!({"seq": seq, "max_values": 0}));
        assert_eq!(capped["truncated"], true);
        assert_eq!(capped["entities"][0]["change"], "modified");
        assert_eq!(capped["entities"][0]["fields"], json!([]));

        let missing = agent
            .try_call("editor.activity_diff", json!({"seq": 9_000_000_000_u64}))
            .expect_err("unknown");
        assert_eq!(missing.data.expect("data")["code"], "activity_not_found");
        for params in [
            json!({}),
            json!({"seq": 1, "max_values": 1.5}),
            json!({"seq": "1"}),
        ] {
            let error = agent
                .try_call("editor.activity_diff", params)
                .expect_err("bad params");
            assert_eq!(error.data.expect("data")["code"], "activity_diff_params");
        }
    }

    struct TextRewrite {
        path: String,
        before: String,
        after: String,
        binary: bool,
    }

    impl EditorCommand for TextRewrite {
        fn apply(&mut self, _world: &mut World) {}
        fn revert(&mut self, _world: &mut World) {}
        fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
            false
        }
        fn changes_level_state(&self) -> bool {
            false
        }
        fn description(&self) -> String {
            format!("Edit {}", self.path)
        }
        fn asset_rewrite(&self) -> Option<AssetRewrite> {
            if self.binary {
                Some(AssetRewrite {
                    path: self.path.clone(),
                    before_text: None,
                    after_text: None,
                    bytes_before: 4,
                    bytes_after: 9,
                })
            } else {
                Some(AssetRewrite {
                    path: self.path.clone(),
                    before_text: Some(self.before.clone()),
                    after_text: Some(self.after.clone()),
                    bytes_before: u64::try_from(self.before.len()).unwrap_or(u64::MAX),
                    bytes_after: u64::try_from(self.after.len()).unwrap_or(u64::MAX),
                })
            }
        }
    }
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;
    use crate::review_notes::acceptance::Agent;
    use crate::selection::Selection;
    use serde_json::json;

    #[test]
    fn activity_diff_view_selects_the_entity() {
        let mut agent = Agent::new();
        let bits = agent.call("editor.spawn", json!({"name": "Activity target"}))["entity"]
            .as_u64()
            .expect("entity");
        let target = crate::command::resolve_entity(agent.app.world(), bits).expect("target");
        let rows = agent.call("editor.activity", json!({}));
        let seq = rows["entries"]
            .as_array()
            .expect("rows")
            .iter()
            .rev()
            .find(|row| row["has_diff"].as_bool() == Some(true))
            .expect("diff row")["seq"]
            .as_u64()
            .expect("seq");
        agent.app.world_mut().resource_mut::<Selection>().clear();
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let draw = |world: &mut World, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 700.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| crate::activity_panel::panel(ui, world));
                },
            );
            output.textures_delta.clear();
            let update = output.platform_output.accesskit_update.expect("accessible tree");
            assert!(crate::a11y_audit::unnamed_widgets(&update).is_empty());
            let focus = update
                .nodes
                .iter()
                .find(|(id, _)| *id == update.focus)
                .and_then(|(_, node)| node.label())
                .unwrap_or_default()
                .to_owned();
            let mut labels: Vec<String> = update
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label().map(str::to_owned))
                .collect();
            // A label's text is the node's value, not its name (`a11y_audit::label_names`).
            // The change kind ("spawned") is that text.
            labels.extend(crate::a11y_audit::label_names(&update));
            (focus, labels)
        };
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        draw(agent.app.world_mut(), vec![]);
        let mut opened = false;
        for _ in 0..24 {
            let (focused, _) = draw(agent.app.world_mut(), vec![key(egui::Key::Tab)]);
            if focused == format!("Diff {seq}") {
                let (_, labels) = draw(agent.app.world_mut(), vec![key(egui::Key::Enter)]);
                assert!(labels.iter().any(|label| label == "spawned"), "{labels:?}");
                opened = true;
                break;
            }
        }
        assert!(opened, "Tab reaches the Diff button");
        let mut selected = false;
        for _ in 0..8 {
            let (focused, _) = draw(agent.app.world_mut(), vec![key(egui::Key::Tab)]);
            if focused == format!("Select entity {bits}") {
                draw(agent.app.world_mut(), vec![key(egui::Key::Enter)]);
                selected = true;
                break;
            }
        }
        assert!(selected, "Tab reaches the diff view's entity button");
        assert_eq!(agent.app.world().resource::<Selection>().primary(), Some(target));
    }
}
