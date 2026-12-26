// SPDX-License-Identifier: MPL-2.0
//! Drops onto the Logic Graph canvas (LOG-07, ADR-14363): an Outliner entity becomes a
//! `scene.resolve_entity` action that writes the entity to a key named after it, and a Content
//! Browser asset fills the matching asset parameter of the action under the pointer, or becomes a new
//! action that plays it. Each drop is one `editor.logic_edit` batch, so it is one undo step and the
//! agent (`editor.logic_drop`) makes the same edit.

use std::collections::BTreeMap;

use regia_ai::logic::{Binding, RESOLVE_ENTITY_TASK};
use regia_ai::logic_edit::{LogicGraphDoc, LogicNodeKind, LogicOp, NodeId};
use regia_ai::state_tree::Literal;

use super::variables::{VarScope, rows};

/// The asset parameters a drop can fill: `(parameter, file suffix, task a drop on the empty canvas
/// adds)`.
pub const ASSET_FIELDS: [(&str, &str, &str); 2] = [
    ("sequence", ".seq.ron", "logic::PlaySequence"),
    ("cue", ".cue.ron", "logic::PlayCue"),
];

/// Why a drop was refused: a protocol reason (lowercase) and a message.
pub type DropRefusal = (&'static str, String);

/// The asset parameter of `task` that `path` fits, if any.
#[must_use]
pub fn asset_param_for(task: &str, path: &str) -> Option<&'static str> {
    let lower = path.to_ascii_lowercase();
    super::bindings::task_params(task)
        .into_iter()
        .filter(|p| p.kind == super::bindings::ParamKind::Asset)
        .find_map(|p| {
            ASSET_FIELDS
                .iter()
                .find(|(name, suffix, _)| *name == p.name && lower.ends_with(suffix))
                .map(|(name, _, _)| *name)
        })
}

/// The `(task, parameter)` a drop of `path` on the empty canvas creates, if any.
#[must_use]
pub fn asset_task_for(path: &str) -> Option<(&'static str, &'static str)> {
    let lower = path.to_ascii_lowercase();
    ASSET_FIELDS
        .iter()
        .find(|(_, suffix, _)| lower.ends_with(suffix))
        .map(|(name, _, task)| (*task, *name))
}

/// A key name from an entity's display name: lowercase ASCII letters, digits and `_` (other runs
/// become one `_`), never empty and never starting with a digit.
#[must_use]
pub fn key_stem(display: &str) -> String {
    let mut out = String::with_capacity(display.len());
    for c in display.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    let mut stem = if trimmed.is_empty() {
        "entity".to_string()
    } else {
        trimmed.to_string()
    };
    if stem.starts_with(|c: char| c.is_ascii_digit()) {
        stem.insert_str(0, "entity_");
    }
    stem
}

/// The `scene.resolve_entity` actions of `doc` and the GUID and key each one names.
fn resolve_nodes(doc: &LogicGraphDoc) -> impl Iterator<Item = (NodeId, &str, &str)> {
    doc.nodes.iter().filter_map(|(id, n)| match &n.kind {
        LogicNodeKind::Action { task, set } if task == RESOLVE_ENTITY_TASK => {
            let text = |k: &str| match set.get(k) {
                Some(Binding::Literal(Literal::String(s))) => Some(s.as_str()),
                _ => None,
            };
            Some((*id, text("guid")?, text("into")?))
        }
        _ => None,
    })
}

/// The entity key a drop of the entity `guid` named `display` writes: the key an existing
/// `scene.resolve_entity` action of the same GUID already fills, else a new key named after the
/// entity, with `_2`, `_3`, ... when the graph already uses that name.
#[must_use]
pub fn entity_key_for(doc: &LogicGraphDoc, guid: &str, display: &str) -> String {
    if let Some((_, _, key)) = resolve_nodes(doc).find(|(_, g, _)| g.eq_ignore_ascii_case(guid)) {
        return key.strip_prefix("entity/").unwrap_or(key).to_string();
    }
    let taken: std::collections::BTreeSet<String> = rows(doc)
        .into_iter()
        .filter(|r| r.scope == VarScope::Entity)
        .map(|r| r.name)
        .collect();
    let stem = key_stem(display);
    if !taken.contains(&stem) {
        return stem;
    }
    (2u32..)
        .map(|n| format!("{stem}_{n}"))
        .find(|k| !taken.contains(k))
        .unwrap_or(stem)
}

/// The edit a drop of the entity `guid` (display name `display`) at canvas position `at` makes: one
/// `scene.resolve_entity` action with `guid` and `into` set. Returns the ops and the key.
///
/// # Errors
///
/// `bad_guid` when `guid` is not a GUID (an entity without `EntityGuid` is refused by the caller).
pub fn entity_drop_ops(
    doc: &LogicGraphDoc,
    guid: &str,
    display: &str,
    at: [f32; 2],
) -> Result<(Vec<LogicOp>, String), DropRefusal> {
    let parsed = guid
        .parse::<regia_core::id::Guid>()
        .map_err(|e| ("bad_guid", e.to_string()))?;
    let key = entity_key_for(doc, guid, display);
    let mut set = BTreeMap::new();
    set.insert(
        "guid".to_string(),
        Binding::Literal(Literal::String(parsed.to_string())),
    );
    set.insert("into".to_string(), Binding::Literal(Literal::String(key.clone())));
    Ok((
        vec![LogicOp::AddAction {
            task: RESOLVE_ENTITY_TASK.to_string(),
            set,
            id: None,
            at: Some(at),
        }],
        key,
    ))
}

/// The edit a drop of the asset `path` makes: on the action `node`, a `set_binding` of its matching
/// asset parameter; with no node, a new action of the task that plays the asset, at `at`. Returns
/// the ops and the parameter filled.
///
/// # Errors
///
/// `unknown_node` (no such node), `no_asset_field` (the node takes no parameter of that asset kind)
/// or `unsupported_asset` (no action plays the asset).
pub fn asset_drop_ops(
    doc: &LogicGraphDoc,
    path: &str,
    node: Option<NodeId>,
    at: [f32; 2],
) -> Result<(Vec<LogicOp>, &'static str), DropRefusal> {
    let value = Binding::Literal(Literal::String(path.to_string()));
    if let Some(node) = node {
        let n = doc
            .nodes
            .get(&node)
            .ok_or_else(|| ("unknown_node", format!("no node {node}")))?;
        let LogicNodeKind::Action { task, .. } = &n.kind else {
            return Err((
                "no_asset_field",
                format!("node {node} is not an action and takes no asset"),
            ));
        };
        let param = asset_param_for(task, path)
            .ok_or_else(|| ("no_asset_field", format!("{task} takes no parameter for {path}")))?;
        return Ok((
            vec![LogicOp::SetBinding {
                node,
                key: param.to_string(),
                value: Some(value),
            }],
            param,
        ));
    }
    let (task, param) = asset_task_for(path).ok_or_else(|| {
        (
            "unsupported_asset",
            format!("no logic action plays {path} (sequences .seq.ron and cues .cue.ron do)"),
        )
    })?;
    let mut set = BTreeMap::new();
    set.insert(param.to_string(), value);
    Ok((
        vec![LogicOp::AddAction {
            task: task.to_string(),
            set,
            id: None,
            at: Some(at),
        }],
        param,
    ))
}

/// The GUID a `scene.resolve_entity` node names, when `node` is one.
#[must_use]
pub fn resolve_guid(doc: &LogicGraphDoc, node: NodeId) -> Option<&str> {
    resolve_nodes(doc)
        .find(|(id, _, _)| *id == node)
        .map(|(_, g, _)| g)
}

/// The edit-world entity carrying `guid` and its display name, if one does.
#[must_use]
pub fn scene_entity(
    world: &mut regia_ecs::prelude::World,
    guid: &str,
) -> Option<(regia_ecs::prelude::Entity, String)> {
    let guid = guid.parse::<regia_core::id::Guid>().ok()?;
    let entity = regia_ai::logic::entity_by_guid(world, guid)?;
    Some((entity, crate::outliner::display_name(world, entity)))
}

/// What was dropped on the canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropSource {
    /// An edit-world entity, as bits (an Outliner drag).
    Entity(u64),
    /// An entity by its stable scene GUID (the agent's form; the entity need not exist).
    Guid(String),
    /// A project asset path (a Content Browser drag).
    Asset(String),
}

/// What a drop did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    /// The graph revision after the edit.
    pub revision: u64,
    /// The nodes the drop added (empty when it filled a field).
    pub created: Vec<NodeId>,
    /// The entity key an entity drop writes.
    pub key: Option<String>,
    /// The asset parameter an asset drop filled or set.
    pub param: Option<&'static str>,
}

/// Drops `source` on the open graph: on the action `node` (assets only) or on the empty canvas at
/// `at`. One `editor.logic_edit` batch, so one undo step.
///
/// # Errors
///
/// `no_graph_open`, `no_entity` (the bits name no live entity), `no_guid` (the entity has no
/// `EntityGuid`, so a graph cannot name it across loads), `not_an_asset_target` (an entity dropped on
/// a node), `drop_entity_not_found` (the entity is hidden), `drop_asset_filter` (the asset is not a
/// sequence or a cue), the refusals of [`entity_drop_ops`] and [`asset_drop_ops`], and any edit refusal.
pub fn drop_onto(
    world: &mut regia_ecs::prelude::World,
    source: &DropSource,
    node: Option<NodeId>,
    at: [f32; 2],
) -> Result<Dropped, DropRefusal> {
    let _span = tracing::trace_span!("logic.drop").entered();
    let Some(doc) = world
        .get_resource::<super::LogicEditor>()
        .filter(|e| e.is_open())
        .map(|e| e.doc.clone())
    else {
        return Err(("no_graph_open", "no logic graph is open".into()));
    };
    let (label, ops, key, param) = match source {
        DropSource::Entity(bits) => {
            let entity = crate::dnd::EntityDrag { entity: *bits }
                .entity()
                .filter(|e| world.get_entity(*e).is_ok())
                .ok_or_else(|| ("no_entity", format!("entity {bits} is not a live entity")))?;
            accept_logic_drop(world, crate::dnd::DropPayload::Entity(entity), None)?;
            let guid = world
                .get::<regia_scene::components::EntityGuid>(entity)
                .map(|g| g.0.to_string())
                .ok_or_else(|| {
                    (
                        "no_guid",
                        format!("entity {bits} has no EntityGuid, so a graph cannot name it"),
                    )
                })?;
            let display = crate::outliner::display_name(world, entity);
            if node.is_some() {
                return Err(not_an_asset_target());
            }
            let (ops, key) = entity_drop_ops(&doc, &guid, &display, at)?;
            ("drop entity", ops, Some(key), None)
        }
        DropSource::Guid(guid) => {
            if node.is_some() {
                return Err(not_an_asset_target());
            }
            let display = scene_entity(world, guid).map_or_else(|| "entity".to_string(), |(_, name)| name);
            let (ops, key) = entity_drop_ops(&doc, guid, &display, at)?;
            ("drop entity", ops, Some(key), None)
        }
        DropSource::Asset(path) => {
            let drag = crate::dnd::ContentDrag {
                path: path.clone(),
                kind: crate::dnd::kind_of_path(path),
            };
            accept_logic_drop(
                world,
                crate::dnd::DropPayload::Asset(&drag),
                Some("*.seq.ron, *.cue.ron"),
            )?;
            let (ops, param) = asset_drop_ops(&doc, path, node, at)?;
            ("drop asset", ops, None, Some(param))
        }
    };
    let created = super::edit(world, label, None, &ops)
        .map_err(|e| (e.error.code, format!("op {}: {}", e.op_index, e.error.message)))?;
    let revision = world
        .get_resource::<super::LogicEditor>()
        .map_or(0, |e| e.revision);
    Ok(Dropped {
        revision,
        created,
        key,
        param,
    })
}

fn accept_logic_drop(
    world: &regia_ecs::prelude::World,
    payload: crate::dnd::DropPayload<'_>,
    asset_filter: Option<&str>,
) -> Result<(), DropRefusal> {
    crate::dnd::drop_verdict(
        world,
        crate::dnd::DropTarget::LogicGraph { asset_filter },
        payload,
    )
    .map(|_| ())
    .map_err(|error| (stable_drop_code(error.code.as_str()), error.message))
}

fn stable_drop_code(code: &str) -> &'static str {
    match code {
        "drop_entity_not_found" => "drop_entity_not_found",
        "drop_asset_filter" => "drop_asset_filter",
        "drop_incompatible_payload" => "drop_incompatible_payload",
        "drop_requires_entity_row" => "drop_requires_entity_row",
        "drop_reparent_cycle" => "drop_reparent_cycle",
        _ => "drop_incompatible_payload",
    }
}

fn not_an_asset_target() -> DropRefusal {
    (
        "not_an_asset_target",
        "an entity drops on the empty canvas, not on a node".into(),
    )
}

/// Resolution of the open graph's `scene.resolve_entity` nodes in the edit world, refreshed once per
/// graph revision: `(revision, node → display name, or None when the GUID resolves to nothing)`.
/// At most [`MAX_RESOLVE_BADGES`] nodes are looked up per refresh.
#[derive(Debug, Clone, Default)]
pub struct ResolveCache {
    revision: Option<u64>,
    names: BTreeMap<NodeId, Option<String>>,
}

/// The most `scene.resolve_entity` nodes one refresh looks up (a bound on per-frame work).
pub const MAX_RESOLVE_BADGES: usize = 512;

impl ResolveCache {
    /// Refreshes the cache when the graph revision moved, or when `force` is set (the panel forces
    /// one refresh a second so a renamed, added or deleted entity shows).
    pub fn refresh(
        &mut self,
        world: &mut regia_ecs::prelude::World,
        doc: &LogicGraphDoc,
        revision: u64,
        force: bool,
    ) {
        if self.revision == Some(revision) && !force {
            return;
        }
        let _span = tracing::trace_span!("logic.resolve_badges").entered();
        self.revision = Some(revision);
        self.names.clear();
        let nodes: Vec<(NodeId, String)> = resolve_nodes(doc)
            .take(MAX_RESOLVE_BADGES)
            .map(|(id, guid, _)| (id, guid.to_string()))
            .collect();
        for (id, guid) in nodes {
            self.names
                .insert(id, scene_entity(world, &guid).map(|(_, name)| name));
        }
    }

    /// `Some(Some(name))` for a node whose GUID resolves, `Some(None)` for one that does not, `None`
    /// for any other node.
    #[must_use]
    pub fn get(&self, node: NodeId) -> Option<Option<&str>> {
        self.names.get(&node).map(Option::as_deref)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ai::logic_edit::apply_ops;

    const GUID: &str = "67e55044-10b1-426f-9247-bb680e5fe0c8";
    const OTHER: &str = "00000000-0000-0000-0000-0000000000a1";

    fn added(doc: &LogicGraphDoc) -> (String, BTreeMap<String, Binding>) {
        let n = doc.nodes.values().last().expect("node");
        match &n.kind {
            LogicNodeKind::Action { task, set } => (task.clone(), set.clone()),
            other => panic!("not an action: {other:?}"),
        }
    }

    #[test]
    fn log07_entity_drop_adds_a_resolve_action_with_a_named_key() {
        let mut doc = LogicGraphDoc::new();
        let (ops, key) = entity_drop_ops(&doc, GUID, "North Gate", [10.0, 20.0]).expect("ops");
        assert_eq!(ops.len(), 1, "one batch, one undo step");
        assert_eq!(key, "north_gate");
        apply_ops(&mut doc, &ops).expect("applies");
        let (task, set) = added(&doc);
        assert_eq!(task, RESOLVE_ENTITY_TASK);
        assert_eq!(set["guid"], Binding::Literal(Literal::String(GUID.into())));
        assert_eq!(
            set["into"],
            Binding::Literal(Literal::String("north_gate".into()))
        );
        // The key is now a graph variable the entity pickers offer.
        assert!(
            rows(&doc)
                .iter()
                .any(|r| r.scope == VarScope::Entity && r.name == "north_gate")
        );
    }

    #[test]
    fn log07_entity_drop_reuses_or_suffixes_the_key() {
        let mut doc = LogicGraphDoc::new();
        let (ops, _) = entity_drop_ops(&doc, GUID, "Gate", [0.0, 0.0]).expect("ops");
        apply_ops(&mut doc, &ops).expect("applies");
        // The same entity again reuses its key.
        assert_eq!(entity_key_for(&doc, GUID, "Gate"), "gate");
        // Another entity with the same name gets a suffix.
        let (ops, key) = entity_drop_ops(&doc, OTHER, "Gate", [0.0, 0.0]).expect("ops");
        assert_eq!(key, "gate_2");
        apply_ops(&mut doc, &ops).expect("applies");
        assert_eq!(
            entity_key_for(&doc, "00000000-0000-0000-0000-0000000000b2", "gate"),
            "gate_3"
        );
        assert_eq!(
            entity_drop_ops(&doc, "nope", "x", [0.0, 0.0])
                .map(|_| ())
                .expect_err("refused")
                .0,
            "bad_guid"
        );
    }

    #[test]
    fn log07_key_stem_is_a_plain_key() {
        assert_eq!(key_stem("North Gate (2)"), "north_gate_2");
        assert_eq!(key_stem("  "), "entity");
        assert_eq!(key_stem("3 doors"), "entity_3_doors");
        assert_eq!(key_stem("Tür"), "t_r");
    }

    #[test]
    fn log07_asset_drop_fills_the_matching_field() {
        let mut doc = LogicGraphDoc::new();
        let mut set = BTreeMap::new();
        set.insert(
            "cue".to_string(),
            Binding::Literal(Literal::String("old.cue.ron".into())),
        );
        let created = apply_ops(
            &mut doc,
            &[LogicOp::AddAction {
                task: "logic::PlayCue".into(),
                set,
                id: None,
                at: None,
            }],
        )
        .expect("adds");
        let node = created[0];
        let (ops, param) =
            asset_drop_ops(&doc, "assets/audio/creak.cue.ron", Some(node), [0.0, 0.0]).expect("fits");
        assert_eq!(param, "cue");
        apply_ops(&mut doc, &ops).expect("applies");
        let (_, set) = added(&doc);
        assert_eq!(
            set["cue"],
            Binding::Literal(Literal::String("assets/audio/creak.cue.ron".into()))
        );
        // A sequence does not fit a cue field.
        let err = asset_drop_ops(&doc, "a.seq.ron", Some(node), [0.0, 0.0])
            .map(|_| ())
            .expect_err("refused");
        assert_eq!(err.0, "no_asset_field");
        // On the empty canvas a sequence becomes a PlaySequence action.
        let (ops, param) = asset_drop_ops(&doc, "a.seq.ron", None, [5.0, 5.0]).expect("adds");
        assert_eq!(param, "sequence");
        assert!(matches!(&ops[0], LogicOp::AddAction { task, .. } if task == "logic::PlaySequence"));
        let err = asset_drop_ops(&doc, "rock.glb", None, [0.0, 0.0])
            .map(|_| ())
            .expect_err("refused");
        assert_eq!(err.0, "unsupported_asset");
    }

    fn open_world() -> regia_ecs::prelude::World {
        let mut world = regia_ecs::prelude::World::new();
        world.insert_resource(crate::command::UndoStack::new());
        let mut editor = super::super::LogicEditor::default();
        editor.new_graph(None);
        world.insert_resource(editor);
        world
    }

    fn depth(world: &regia_ecs::prelude::World) -> usize {
        world.resource::<crate::command::UndoStack>().undo_depth()
    }

    #[test]
    fn log07_outliner_entity_drop_is_one_undoable_step() {
        let mut world = open_world();
        let guid: regia_core::id::Guid = GUID.parse().expect("guid");
        let gate = world
            .spawn((
                regia_scene::components::EntityGuid(guid),
                regia_scene::components::Name::new("North Gate"),
            ))
            .id();
        let before = depth(&world);
        let dropped = drop_onto(
            &mut world,
            &DropSource::Entity(gate.to_bits()),
            None,
            [40.0, 60.0],
        )
        .expect("drops");
        assert_eq!(dropped.key.as_deref(), Some("north_gate"));
        assert_eq!(dropped.created.len(), 1);
        assert_eq!(depth(&world), before + 1, "one undo step");
        let doc = world.resource::<super::super::LogicEditor>().doc.clone();
        assert_eq!(resolve_guid(&doc, dropped.created[0]), Some(GUID));
        // The node shows the entity's name while it resolves, and a badge once it does not.
        let mut cache = ResolveCache::default();
        cache.refresh(&mut world, &doc, 1, false);
        assert_eq!(cache.get(dropped.created[0]), Some(Some("North Gate")));
        world.despawn(gate);
        cache.refresh(&mut world, &doc, 1, true);
        assert_eq!(cache.get(dropped.created[0]), Some(None));
        world.resource_scope(
            |world, mut stack: regia_ecs::prelude::Mut<crate::command::UndoStack>| {
                assert!(stack.undo(world));
            },
        );
        assert!(
            world.resource::<super::super::LogicEditor>().doc.nodes.is_empty(),
            "undo removes it"
        );
    }

    #[test]
    fn log07_entity_drop_refusals() {
        let mut world = open_world();
        let bare = world.spawn_empty().id();
        let err = drop_onto(&mut world, &DropSource::Entity(bare.to_bits()), None, [0.0, 0.0])
            .expect_err("refused");
        assert_eq!(err.0, "no_guid");
        let err =
            drop_onto(&mut world, &DropSource::Guid(GUID.into()), Some(1), [0.0, 0.0]).expect_err("refused");
        assert_eq!(err.0, "not_an_asset_target");
        // A GUID with no entity in the scene still drops (the graph may run in another scene).
        let dropped = drop_onto(&mut world, &DropSource::Guid(GUID.into()), None, [0.0, 0.0]).expect("drops");
        assert_eq!(dropped.key.as_deref(), Some("entity"));
        world.remove_resource::<super::super::LogicEditor>();
        let err = drop_onto(
            &mut world,
            &DropSource::Asset("a.cue.ron".into()),
            None,
            [0.0, 0.0],
        )
        .expect_err("refused");
        assert_eq!(err.0, "no_graph_open");
    }

    #[test]
    fn kib_editor_graph_interaction_logic_drop_refuses_incompatible_asset() {
        let mut world = open_world();
        let err = drop_onto(
            &mut world,
            &DropSource::Asset("rock.glb".into()),
            None,
            [0.0, 0.0],
        )
        .expect_err("mesh");
        assert_eq!(err.0, "drop_asset_filter");
        assert!(
            world.resource::<super::super::LogicEditor>().doc.nodes.is_empty(),
            "a refused drop does not edit"
        );
        let dropped = drop_onto(
            &mut world,
            &DropSource::Asset("a.seq.ron".into()),
            None,
            [1.0, 2.0],
        )
        .expect("sequence");
        assert_eq!(dropped.param, Some("sequence"));
        assert_eq!(world.resource::<super::super::LogicEditor>().doc.nodes.len(), 1);
    }
}
