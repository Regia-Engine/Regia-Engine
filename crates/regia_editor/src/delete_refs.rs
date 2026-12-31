// SPDX-License-Identifier: MPL-2.0
//! Delete with entity referrers (ADR-13300): before entities are deleted, the editor looks for
//! other entities whose components point at them through reflected `Entity` fields (the
//! Inspector's entity reference fields). When there are any, the Outliner and the viewport show a
//! warning that lists them and offers to clear those fields in the same undo step as the delete.
//!
//! - [`entity_referrers`] is the pure scan: every non-internal entity outside the deleted
//!   subtrees, every reflected component except the hierarchy links (`ChildOf`, `Children`),
//!   walked through structs, tuples, enum variants, lists and arrays. Map and set values are not
//!   addressed by position, so they are not listed.
//! - [`ClearEntityRefs`] sets an `Option<Entity>` field to `None` and any other listed field to
//!   `Entity::PLACEHOLDER` (the "none" value of an entity field; a list keeps its length, so the
//!   other elements keep their positions). Its revert resolves each old target through `crate::command::resolve_entity`,
//!   so after the delete is undone the fields point at the re-spawned entities, not at their old
//!   ids.
//! - [`delete_with_referrers`] deletes, optionally clearing, as one undo entry; [`request_delete`]
//!   is what the UI calls: it deletes at once when nothing refers to the entities and otherwise
//!   opens the warning ([`PendingDelete`], drawn by [`window`]).
//!
//! The agent surface is `editor.delete { clear_references }` (its result lists `referrers`) and
//! `editor.delete_referrers` (`book/agents/outliner-batch-edits.md`).

use std::any::TypeId;
use std::collections::HashSet;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, ReflectMut, ReflectRef};
use serde_json::{Value, json};

use crate::command::{DespawnEntities, EditorCommand, UndoStack, entity_from_bits, resolve_entity};
use crate::hierarchy_ops::{CommandBatch, HierarchyError};
use crate::selection::Selection;

/// Deepest nesting the reflection walk follows inside one component.
const MAX_FIELD_DEPTH: usize = 32;

/// One step into a reflected value: a field (struct, tuple struct, tuple or enum variant field,
/// by index) or an element (list or array, by index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Field(usize),
    Item(usize),
}

/// One entity reference field that points into a set of entities about to be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Referrer {
    /// The entity holding the reference.
    pub entity: Entity,
    /// The component's full type path.
    pub component: String,
    /// The component's short type name, for display.
    pub component_short: String,
    /// The field inside the component (`target`, `targets[2]`, `link.0`); an `Option<Entity>`
    /// field is named without its variant (`maybe`).
    pub field: String,
    /// The entity it refers to (one of the deleted ones).
    pub target: Entity,
    steps: Vec<Step>,
}

/// Every entity in the subtrees of `roots` (the roots included).
fn subtrees(world: &World, roots: &[Entity]) -> HashSet<Entity> {
    let mut out = HashSet::new();
    for &root in roots {
        out.extend(crate::outliner::subtree_of(world, root));
    }
    out
}

/// The entity reference fields outside the subtrees of `roots` that point into them, sorted by
/// referrer, component and field. Editor-internal entities are skipped, and so are the hierarchy
/// links: a child's `ChildOf` is deleted with it.
#[must_use]
pub fn entity_referrers(world: &World, roots: &[Entity]) -> Vec<Referrer> {
    let _span = tracing::info_span!("delete_refs::entity_referrers", roots = roots.len()).entered();
    let deleted = subtrees(world, roots);
    if deleted.is_empty() {
        return Vec::new();
    }
    let Some(registry) = world.get_resource::<AppTypeRegistry>() else {
        return Vec::new();
    };
    let registry = registry.read();
    let skip = [TypeId::of::<ChildOf>(), TypeId::of::<Children>()];
    let mut out = Vec::new();
    for entity_ref in world.iter_entities() {
        let entity = entity_ref.id();
        if deleted.contains(&entity) || crate::visibility::is_hidden(world, entity) {
            continue;
        }
        let Ok(infos) = world.inspect_entity(entity) else {
            continue;
        };
        for (_, info) in infos {
            let Some(type_id) = info.type_id() else { continue };
            if skip.contains(&type_id) {
                continue;
            }
            let Some(registration) = registry.get(type_id) else {
                continue;
            };
            let Some(reflect) = registration.data::<ReflectComponent>() else {
                continue;
            };
            let Some(value) = reflect.reflect(entity_ref) else {
                continue;
            };
            let table = registration.type_info().type_path_table();
            let mut found = Vec::new();
            walk(
                value.as_partial_reflect(),
                &deleted,
                &mut Vec::new(),
                &mut String::new(),
                &mut found,
            );
            for (steps, field, target) in found {
                out.push(Referrer {
                    entity,
                    component: table.path().to_string(),
                    component_short: table.short_path().to_string(),
                    field,
                    target,
                    steps,
                });
            }
        }
    }
    out.sort_by(|a, b| {
        (a.entity.to_bits(), &a.component, &a.field).cmp(&(b.entity.to_bits(), &b.component, &b.field))
    });
    out
}

/// Collects the `Entity` values under `value` that are in `deleted`, with their steps and display
/// path.
fn walk(
    value: &dyn PartialReflect,
    deleted: &HashSet<Entity>,
    steps: &mut Vec<Step>,
    path: &mut String,
    out: &mut Vec<(Vec<Step>, String, Entity)>,
) {
    if steps.len() > MAX_FIELD_DEPTH {
        return;
    }
    if let Some(entity) = value.try_downcast_ref::<Entity>() {
        if deleted.contains(entity) {
            out.push((steps.clone(), path.clone(), *entity));
        }
        return;
    }
    // `Option<Entity>` is listed as the option itself, so clearing it can write `None`.
    if let Some(option) = value.try_downcast_ref::<Option<Entity>>() {
        if let Some(entity) = option.filter(|e| deleted.contains(e)) {
            out.push((steps.clone(), path.clone(), entity));
        }
        return;
    }
    let mut visit = |child: &dyn PartialReflect, step: Step, part: String| {
        let before = path.len();
        if !path.is_empty() && !part.starts_with('[') {
            path.push('.');
        }
        path.push_str(&part);
        steps.push(step);
        walk(child, deleted, steps, path, out);
        steps.pop();
        path.truncate(before);
    };
    match value.reflect_ref() {
        ReflectRef::Struct(s) => {
            for i in 0..s.field_len() {
                if let Some(field) = s.field_at(i) {
                    let name = s.name_at(i).map_or_else(|| i.to_string(), str::to_string);
                    visit(field, Step::Field(i), name);
                }
            }
        }
        ReflectRef::TupleStruct(s) => {
            for i in 0..s.field_len() {
                if let Some(field) = s.field(i) {
                    visit(field, Step::Field(i), i.to_string());
                }
            }
        }
        ReflectRef::Tuple(t) => {
            for i in 0..t.field_len() {
                if let Some(field) = t.field(i) {
                    visit(field, Step::Field(i), i.to_string());
                }
            }
        }
        ReflectRef::Enum(e) => {
            for i in 0..e.field_len() {
                if let Some(field) = e.field_at(i) {
                    let name = e.name_at(i).map_or_else(|| i.to_string(), str::to_string);
                    visit(field, Step::Field(i), name);
                }
            }
        }
        ReflectRef::List(l) => {
            for i in 0..l.len() {
                if let Some(item) = l.get(i) {
                    visit(item, Step::Item(i), format!("[{i}]"));
                }
            }
        }
        ReflectRef::Array(a) => {
            for i in 0..a.len() {
                if let Some(item) = a.get(i) {
                    visit(item, Step::Item(i), format!("[{i}]"));
                }
            }
        }
        _ => {}
    }
}

/// The value `steps` lead to under `value`.
fn follow_mut<'a>(value: &'a mut dyn PartialReflect, steps: &[Step]) -> Option<&'a mut dyn PartialReflect> {
    let Some((&step, rest)) = steps.split_first() else {
        return Some(value);
    };
    let child = match (value.reflect_mut(), step) {
        (ReflectMut::Struct(s), Step::Field(i)) => s.field_at_mut(i),
        (ReflectMut::TupleStruct(s), Step::Field(i)) => s.field_mut(i),
        (ReflectMut::Tuple(t), Step::Field(i)) => t.field_mut(i),
        (ReflectMut::Enum(e), Step::Field(i)) => e.field_at_mut(i),
        (ReflectMut::List(l), Step::Item(i)) => l.get_mut(i),
        (ReflectMut::Array(a), Step::Item(i)) => a.get_mut(i),
        _ => None,
    }?;
    follow_mut(child, rest)
}

/// Writes `value` into the entity field at `steps` of `component` on `referrer` (`None` clears it:
/// `None` in an `Option<Entity>`, `Entity::PLACEHOLDER` in an `Entity`); `false` when the entity,
/// component or field is gone.
fn write_entity_field(
    world: &mut World,
    referrer: Entity,
    component: &str,
    steps: &[Step],
    value: Option<Entity>,
) -> bool {
    let Some(registry) = world.get_resource::<AppTypeRegistry>().cloned() else {
        return false;
    };
    let registry = registry.read();
    let Some(reflect) = registry
        .get_with_type_path(component)
        .and_then(|r| r.data::<ReflectComponent>().cloned())
    else {
        return false;
    };
    let Ok(mut entity_mut) = world.get_entity_mut(referrer) else {
        return false;
    };
    let Some(mut target) = reflect.reflect_mut(&mut entity_mut) else {
        return false;
    };
    let Some(field) = follow_mut(target.as_partial_reflect_mut(), steps) else {
        return false;
    };
    if let Some(slot) = field.try_downcast_mut::<Option<Entity>>() {
        *slot = value;
        return true;
    }
    match field.try_downcast_mut::<Entity>() {
        Some(slot) => {
            *slot = value.unwrap_or(Entity::PLACEHOLDER);
            true
        }
        None => false,
    }
}

/// One cleared entity reference field, by ids that survive a delete and its undo.
#[derive(Debug, Clone)]
struct ClearedField {
    referrer: u64,
    component: String,
    steps: Vec<Step>,
    target: u64,
}

/// Clears entity reference fields (`None`, or `Entity::PLACEHOLDER` for a plain `Entity`); the revert points each
/// field back at its target, following [`crate::command::EntityRemap`] so a target that a later
/// revert re-spawned under a new id is found.
pub struct ClearEntityRefs {
    fields: Vec<ClearedField>,
}

impl ClearEntityRefs {
    /// The command that clears `referrers`.
    #[must_use]
    pub fn new(referrers: &[Referrer]) -> Self {
        Self {
            fields: referrers
                .iter()
                .map(|r| ClearedField {
                    referrer: r.entity.to_bits(),
                    component: r.component.clone(),
                    steps: r.steps.clone(),
                    target: r.target.to_bits(),
                })
                .collect(),
        }
    }

    /// How many fields it clears.
    #[must_use]
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Whether it clears nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

impl EditorCommand for ClearEntityRefs {
    fn touched(&self) -> Vec<crate::command::CommandTouch> {
        self.fields
            .iter()
            .map(|f| crate::command::CommandTouch::entity(f.referrer, Some(f.component.clone())))
            .collect()
    }

    fn apply(&mut self, world: &mut World) {
        for field in &self.fields {
            let Some(referrer) = resolve_entity(world, field.referrer) else {
                continue;
            };
            if !write_entity_field(world, referrer, &field.component, &field.steps, None) {
                tracing::warn!(target: "regia_editor", "clear reference: {} on {} is gone", field.component, field.referrer);
            }
        }
    }

    fn revert(&mut self, world: &mut World) {
        for field in self.fields.iter().rev() {
            let Some(referrer) = resolve_entity(world, field.referrer) else {
                continue;
            };
            // A target that cannot come back (no guid) gets its old id, the state before the clear.
            let target = resolve_entity(world, field.target)
                .or_else(|| entity_from_bits(field.target))
                .unwrap_or(Entity::PLACEHOLDER);
            if !write_entity_field(world, referrer, &field.component, &field.steps, Some(target)) {
                tracing::warn!(target: "regia_editor", "restore reference: {} on {} is gone", field.component, field.referrer);
            }
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Clear {} entity references", self.fields.len())
    }
}

/// What [`delete_with_referrers`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteOutcome {
    /// The deleted roots.
    pub deleted: Vec<Entity>,
    /// The entity reference fields that pointed into the deleted subtrees.
    pub referrers: Vec<Referrer>,
    /// How many of them were cleared (0 unless clearing was asked for).
    pub cleared: usize,
}

/// Deletes `entities` with their subtrees as one undo entry and, when `clear` is set, clears the
/// entity reference fields that point into them in that same entry. Prunes the selection.
///
/// # Errors
/// When an entity is missing or internal, none is given, one sits on a `ChildOf` cycle, or one
/// cannot be written for the undo.
pub fn delete_with_referrers(
    world: &mut World,
    entities: &[Entity],
    clear: bool,
) -> Result<DeleteOutcome, HierarchyError> {
    crate::hierarchy_ops::validate_entities(world, entities)?;
    crate::hierarchy_ops::refuse_parent_cycles(world, entities)?;
    let top = crate::hierarchy_ops::top_level(world, entities);
    let referrers = entity_referrers(world, &top);
    let mut despawn = DespawnEntities::prepared(world, top.iter().map(|e| e.to_bits()).collect())
        .map_err(|err| HierarchyError::Scene(err.reason))?;
    let cleared = if clear && !referrers.is_empty() {
        let clear_refs = ClearEntityRefs::new(&referrers);
        let label = format!(
            "Delete {} entities and clear {} references",
            top.len(),
            clear_refs.len()
        );
        let cleared = clear_refs.len();
        let mut commands: Vec<Box<dyn EditorCommand>> = Vec::with_capacity(2);
        crate::command::apply_next(world, &mut commands, Box::new(clear_refs));
        crate::command::apply_next(world, &mut commands, Box::new(despawn));
        push(world, Box::new(CommandBatch { label, commands }));
        cleared
    } else {
        despawn.apply_or_unwind(world);
        push(world, Box::new(despawn));
        0
    };
    let mut selection = world
        .get_resource_or_insert_with::<Selection>(Selection::default)
        .clone();
    selection.retain_alive(world);
    world.insert_resource(selection);
    Ok(DeleteOutcome {
        deleted: top,
        referrers,
        cleared,
    })
}

/// Pushes `command` as its own undo entry.
fn push(world: &mut World, command: Box<dyn EditorCommand>) {
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.seal();
    stack.push(command);
    stack.seal();
}

/// A delete waiting for the user's answer in the referrer warning.
#[derive(Resource, Debug, Clone, Default)]
pub struct PendingDelete {
    /// The entities to delete.
    pub entities: Vec<Entity>,
    /// What refers to them.
    pub referrers: Vec<Referrer>,
}

/// What [`request_delete`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteRequest {
    /// Nothing referred to the entities: they are deleted (the roots).
    Deleted(Vec<Entity>),
    /// The warning is open, listing this many referrers.
    Warned(usize),
}

/// The UI's Delete (Outliner Delete key and menu, the viewport's Edit ▸ Delete): deletes at once
/// when nothing outside refers to `entities`, otherwise opens the referrer warning.
///
/// # Errors
/// As [`delete_with_referrers`].
pub fn request_delete(world: &mut World, entities: &[Entity]) -> Result<DeleteRequest, HierarchyError> {
    crate::hierarchy_ops::validate_entities(world, entities)?;
    crate::hierarchy_ops::refuse_parent_cycles(world, entities)?;
    let top = crate::hierarchy_ops::top_level(world, entities);
    let referrers = entity_referrers(world, &top);
    if referrers.is_empty() {
        return delete_with_referrers(world, entities, false)
            .map(|done| DeleteRequest::Deleted(done.deleted));
    }
    let count = referrers.len();
    world.insert_resource(PendingDelete {
        entities: entities.to_vec(),
        referrers,
    });
    Ok(DeleteRequest::Warned(count))
}

/// [`request_delete`] on the editor selection, as a status line (the shell's Edit ▸ Delete).
pub fn request_delete_selection(world: &mut World) -> String {
    let selected: Vec<Entity> = world
        .get_resource::<Selection>()
        .map(|s| s.entities().to_vec())
        .unwrap_or_default();
    if selected.is_empty() {
        return String::new();
    }
    match request_delete(world, &selected) {
        Ok(_) => String::new(),
        Err(err) => format!("Edit/Delete: {err}"),
    }
}

/// The answer to the referrer warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningAnswer {
    /// Delete and clear the references (one undo step).
    DeleteAndClear,
    /// Delete and leave the references as they are.
    Delete,
    /// Delete nothing.
    Cancel,
}

/// Carries out the answer to the open warning; `None` when no warning is open.
pub fn answer_warning(
    world: &mut World,
    answer: WarningAnswer,
) -> Option<Result<DeleteOutcome, HierarchyError>> {
    let pending = world.remove_resource::<PendingDelete>()?;
    let alive: Vec<Entity> = pending
        .entities
        .iter()
        .copied()
        .filter(|e| world.get_entity(*e).is_ok())
        .collect();
    match answer {
        WarningAnswer::Cancel => None,
        WarningAnswer::DeleteAndClear => Some(delete_with_referrers(world, &alive, true)),
        WarningAnswer::Delete => Some(delete_with_referrers(world, &alive, false)),
    }
}

/// Draws the referrer warning while a delete waits for an answer.
pub fn window(ctx: &egui::Context, world: &mut World) {
    let Some(pending) = world.get_resource::<PendingDelete>() else {
        return;
    };
    let _span = tracing::info_span!("delete_refs::window").entered();
    let count = pending.entities.len();
    let rows: Vec<(String, String)> = pending
        .referrers
        .iter()
        .map(|r| {
            let field = if r.field.is_empty() {
                r.component_short.clone()
            } else {
                format!("{}.{}", r.component_short, r.field)
            };
            (
                format!("{} · {}", crate::outliner::display_name(world, r.entity), field),
                crate::outliner::display_name(world, r.target),
            )
        })
        .collect();
    let mut answer = None;
    crate::dialog_chrome::dialog(tr!("ed-delete-refs-title", "Delete referenced entities"))
        .resizable(true)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(tr!(
                "ed-delete-refs-intro",
                "Reference fields: { $refs }. Selected entities: { $count }.",
                refs = rows.len(),
                count = count
            ));
            let row_height = ui.text_style_height(&egui::TextStyle::Body) + ui.spacing().item_spacing.y;
            egui::ScrollArea::vertical()
                .max_height(row_height * 12.0)
                .auto_shrink([false, true])
                .show_rows(ui, row_height, rows.len(), |ui, range| {
                    for (referrer, target) in &rows[range] {
                        let text = tr!(
                            "ed-delete-refs-row",
                            "{ $referrer } → { $target }",
                            referrer = referrer.as_str(),
                            target = target.as_str()
                        );
                        let response = ui.label(text.clone());
                        crate::a11y_audit::name(response, egui::WidgetType::Label, &text);
                    }
                });
            crate::dialog_chrome::footer(ui, |ui| {
                use crate::controls::ButtonKind;
                let styled = crate::agent_parity::action_button_styled;
                if styled(
                    ui,
                    &crate::agent_parity::DELETE_REFS_CLEAR,
                    ButtonKind::Danger,
                    None,
                )
                .clicked()
                {
                    answer = Some(WarningAnswer::DeleteAndClear);
                }
                if styled(
                    ui,
                    &crate::agent_parity::DELETE_REFS_KEEP,
                    ButtonKind::Secondary,
                    None,
                )
                .clicked()
                {
                    answer = Some(WarningAnswer::Delete);
                }
                if styled(
                    ui,
                    &crate::agent_parity::DELETE_REFS_CANCEL,
                    ButtonKind::Secondary,
                    None,
                )
                .clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    answer = Some(WarningAnswer::Cancel);
                }
            });
        });
    if let Some(answer) = answer
        && let Some(Err(err)) = answer_warning(world, answer)
    {
        tracing::warn!(target: "regia_editor", "delete: {err} ({})", err.code());
    }
}

/// One referrer as the agent reports it.
#[must_use]
pub fn referrer_json(world: &World, referrer: &Referrer) -> Value {
    json!({
        "entity": referrer.entity.to_bits(),
        "name": crate::outliner::display_name(world, referrer.entity),
        "component": referrer.component_short,
        "field": referrer.field,
        "target": referrer.target.to_bits(),
    })
}

/// `editor.delete_referrers`: what refers to `entities` (absent = the selection), without
/// deleting anything.
fn delete_referrers_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entities = crate::hierarchy_agent::entities_param(world, params)?;
    crate::hierarchy_ops::validate_entities(world, &entities)
        .map_err(|err| crate::hierarchy_agent::hierarchy_rpc_error(&err))?;
    crate::hierarchy_ops::refuse_parent_cycles(world, &entities)
        .map_err(|err| crate::hierarchy_agent::hierarchy_rpc_error(&err))?;
    let top = crate::hierarchy_ops::top_level(world, &entities);
    let referrers = entity_referrers(world, &top);
    Ok(json!({
        "entities": top.iter().map(|e| e.to_bits()).collect::<Vec<_>>(),
        "referrers": referrers.iter().map(|r| referrer_json(world, r)).collect::<Vec<_>>(),
    }))
}

/// The referrer query (`editor.delete_referrers`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.delete_referrers",
            tool: "editor_delete_referrers",
            description: "List the entity reference fields outside the given entities' subtrees that point into \
                them: what a delete would leave pointing at nothing. Read-only; editor.delete with \
                clear_references: true clears them in the delete's undo step. Refusals carry \
                data.hierarchy_error.",
            params: &[ParamSchema {
                name: "entities",
                kind: "array",
                required: false,
                description: "Entity ids; absent = the editor selection.",
            }],
            result: "{ entities, referrers: [{ entity, name, component, field, target }] }",
            mutating: false,
            permission: Permission::Read,
        },
        delete_referrers_method as crate::viewport_agent::Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{redo_world, undo_world};
    use regia_scene::prelude::{EntityGuid, Name, Transform};

    /// A component with an entity reference field and a list of them.
    #[derive(Component, Reflect, Clone, Debug, PartialEq)]
    #[reflect(Component, Default)]
    struct Follows {
        target: Entity,
        extra: Vec<Entity>,
        maybe: Option<Entity>,
    }

    impl Default for Follows {
        fn default() -> Self {
            Self {
                target: Entity::PLACEHOLDER,
                extra: Vec::new(),
                maybe: None,
            }
        }
    }

    fn app() -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<Follows>();
        app.init_resource::<UndoStack>();
        app
    }

    fn spawn(world: &mut World, name: &str, parent: Option<Entity>) -> Entity {
        let entity = world
            .spawn((
                Name::new(name.to_string()),
                Transform::default(),
                EntityGuid::new_random(),
            ))
            .id();
        if let Some(parent) = parent {
            world.entity_mut(entity).insert(ChildOf(parent));
        }
        entity
    }

    fn by_name(world: &World, name: &str) -> Option<Entity> {
        world
            .iter_entities()
            .map(|e| e.id())
            .find(|e| world.get::<Name>(*e).is_some_and(|n| n.as_str() == name))
    }

    /// OUT-14: a delete lists the entity reference fields pointing into the deleted subtree
    /// (not the hierarchy links, not referrers inside the subtree), clears them in the same undo
    /// step, and undo points them back at the re-spawned entities.
    #[test]
    fn delete_lists_referrers_and_clears_them_in_one_undo_step() {
        let mut app = app();
        let world = app.world_mut();
        let door = spawn(world, "Door", None);
        let hinge = spawn(world, "Hinge", Some(door));
        let lamp = spawn(world, "Lamp", None);
        let guard = spawn(world, "Guard", None);
        let inner = spawn(world, "Inner", Some(door));
        world.entity_mut(guard).insert(Follows {
            target: door,
            extra: vec![lamp, hinge],
            maybe: Some(hinge),
        });
        // A referrer inside the deleted subtree goes away with it: not listed.
        world.entity_mut(inner).insert(Follows {
            target: door,
            ..Follows::default()
        });

        let found = entity_referrers(world, &[door]);
        let fields: Vec<(Entity, &str, Entity)> = found
            .iter()
            .map(|r| (r.entity, r.field.as_str(), r.target))
            .collect();
        assert_eq!(
            fields,
            [
                (guard, "extra[1]", hinge),
                (guard, "maybe", hinge),
                (guard, "target", door)
            ],
            "every entity field of Guard that points into Door's subtree, and nothing else"
        );

        let depth = world.resource::<UndoStack>().undo_depth();
        let done = delete_with_referrers(world, &[door], true).expect("delete");
        assert_eq!(done.deleted, [door]);
        assert_eq!(done.cleared, 3);
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth + 1,
            "the clear and the delete are one undo step"
        );
        assert!(by_name(world, "Door").is_none() && by_name(world, "Hinge").is_none());
        let follows = world.get::<Follows>(guard).expect("guard keeps Follows");
        assert_eq!(follows.target, Entity::PLACEHOLDER);
        assert_eq!(
            follows.extra,
            [lamp, Entity::PLACEHOLDER],
            "the lamp reference is kept"
        );
        assert_eq!(follows.maybe, None);

        assert!(undo_world(world), "one undo");
        let door2 = by_name(world, "Door").expect("door is back");
        let hinge2 = by_name(world, "Hinge").expect("hinge is back");
        let follows = world.get::<Follows>(guard).expect("guard keeps Follows");
        assert_eq!(
            follows.target, door2,
            "the reference points at the re-spawned door"
        );
        assert_eq!(follows.extra, [lamp, hinge2]);
        assert_eq!(follows.maybe, Some(hinge2));

        assert!(redo_world(world));
        assert!(by_name(world, "Door").is_none());
        let follows = world.get::<Follows>(guard).expect("guard keeps Follows");
        assert_eq!(follows.target, Entity::PLACEHOLDER, "redo clears again");
        assert_eq!(follows.extra, [lamp, Entity::PLACEHOLDER]);
    }

    /// The UI path: no referrers deletes at once, referrers open the warning, Cancel deletes
    /// nothing, and the plain Delete answer leaves the fields alone.
    #[test]
    fn request_delete_warns_only_when_something_refers() {
        let mut app = app();
        let world = app.world_mut();
        let crate_e = spawn(world, "Crate", None);
        let door = spawn(world, "Door", None);
        let guard = spawn(world, "Guard", None);
        world.entity_mut(guard).insert(Follows {
            target: door,
            ..Follows::default()
        });

        assert_eq!(
            request_delete(world, &[crate_e]),
            Ok(DeleteRequest::Deleted(vec![crate_e]))
        );
        assert_eq!(request_delete(world, &[door]), Ok(DeleteRequest::Warned(1)));
        assert!(
            world.get_entity(door).is_ok(),
            "the warning deletes nothing by itself"
        );
        assert!(answer_warning(world, WarningAnswer::Cancel).is_none());
        assert!(world.get_entity(door).is_ok() && world.get_resource::<PendingDelete>().is_none());

        assert_eq!(request_delete(world, &[door]), Ok(DeleteRequest::Warned(1)));
        let done = answer_warning(world, WarningAnswer::Delete)
            .expect("a warning was open")
            .expect("delete");
        assert_eq!((done.deleted, done.cleared), (vec![door], 0));
        assert_eq!(
            world.get::<Follows>(guard).map(|f| f.target),
            Some(door),
            "left as it was"
        );
    }

    #[derive(Reflect, Clone, Debug, Default)]
    #[reflect(Default)]
    enum NestedMode {
        #[default]
        Off,
        Pair(Entity, Option<Entity>),
    }

    #[derive(Component, Reflect, Clone, Debug)]
    #[reflect(Component, Default)]
    struct NestedLinks {
        tuple: (Entity, Option<Entity>),
        array: [Entity; 2],
        mode: NestedMode,
    }

    impl Default for NestedLinks {
        fn default() -> Self {
            Self {
                tuple: (Entity::PLACEHOLDER, None),
                array: [Entity::PLACEHOLDER; 2],
                mode: NestedMode::Off,
            }
        }
    }

    #[test]
    fn nested_tuple_array_and_enum_references_clear_and_restore_without_changing_shape() {
        let mut app = app();
        app.register_type::<NestedLinks>();
        let world = app.world_mut();
        let target = spawn(world, "Target", None);
        let other = spawn(world, "Other", None);
        let holder = spawn(world, "Holder", None);
        world.entity_mut(holder).insert(NestedLinks {
            tuple: (target, Some(target)),
            array: [other, target],
            mode: NestedMode::Pair(target, Some(other)),
        });
        let refs = entity_referrers(world, &[target]);
        assert_eq!(
            refs.iter().map(|r| r.field.as_str()).collect::<Vec<_>>(),
            ["array[1]", "mode.0", "tuple.0", "tuple.1"]
        );
        let mut clear = ClearEntityRefs::new(&refs);
        clear.apply(world);
        let links = world.get::<NestedLinks>(holder).expect("links");
        assert_eq!(links.tuple, (Entity::PLACEHOLDER, None));
        assert_eq!(links.array, [other, Entity::PLACEHOLDER]);
        assert!(matches!(links.mode, NestedMode::Pair(e, Some(o)) if e == Entity::PLACEHOLDER && o == other));
        clear.revert(world);
        let links = world.get::<NestedLinks>(holder).expect("links");
        assert_eq!(links.tuple, (target, Some(target)));
        assert_eq!(links.array, [other, target]);
        assert!(matches!(links.mode, NestedMode::Pair(e, Some(o)) if e == target && o == other));
    }

    #[test]
    fn cleared_references_survive_scene_ron_save_and_reload() {
        use regia_ecs::serialize::{EntityIdMap, ReflectCodec};
        use regia_scene::format::SceneFile;
        use regia_scene::spawn::{SnapshotFilter, SpawnOptions, snapshot_scene, spawn_scene};

        let mut source = app();
        let world = source.world_mut();
        let target = spawn(world, "Removed", None);
        let kept_source = spawn(world, "Kept", None);
        let holder_source = spawn(world, "Holder", None);
        world.entity_mut(holder_source).insert(Follows {
            target,
            extra: vec![target, kept_source],
            maybe: Some(target),
        });
        delete_with_referrers(world, &[target], true).expect("delete and clear");
        let file = snapshot_scene(world, &SnapshotFilter::default()).expect("snapshot");
        let ron = file.to_ron_string().expect("scene RON");
        let file = SceneFile::from_ron_str(&ron).expect("parse scene RON");
        let mut loaded = app();
        // Allocate extra destination entities so reloaded ids differ from source ids.
        for _ in 0..16 {
            loaded.world_mut().spawn_empty();
        }
        spawn_scene(loaded.world_mut(), &file, &SpawnOptions::default()).expect("reload");
        let world = loaded.world();
        let holder_loaded = by_name(world, "Holder").expect("holder restored");
        let kept_loaded = by_name(world, "Kept").expect("unrelated target restored");
        assert_ne!(kept_loaded, kept_source);
        let follows = world.get::<Follows>(holder_loaded).expect("component restored");
        assert_eq!(follows.target, Entity::PLACEHOLDER);
        assert_eq!(follows.maybe, None);
        // `snapshot_scene` / `spawn_scene` serialize reflected `Entity` fields without an
        // `EntityIdMapper`, preserving raw `Entity::to_bits()` (specs/10 § 2.3).
        assert_eq!(follows.extra, [Entity::PLACEHOLDER, kept_source]);
        assert!(by_name(world, "Removed").is_none());

        // With `EntityIdMap` keyed by `EntityGuid` (specs/10 § 2.3), cleared fields stay
        // `Entity::PLACEHOLDER` / `None` while the retained target remaps to its reloaded id.
        let mut save_map = EntityIdMap::new();
        for entity_ref in source.world().iter_entities() {
            if let Some(guid) = entity_ref.get::<EntityGuid>() {
                save_map.insert(entity_ref.id(), guid.0.as_u128());
            }
        }
        let source_registry = source.world().resource::<AppTypeRegistry>().0.clone();
        let source_registry = source_registry.read();
        let source_follows = source
            .world()
            .get::<Follows>(holder_source)
            .expect("source follows");
        let mapped_ron = ReflectCodec::new(&source_registry)
            .entity_mapper(&mut save_map)
            .to_ron_typed(source_follows.as_partial_reflect())
            .expect("serialize with EntityIdMap");
        drop(source_registry);

        let mut load_map = EntityIdMap::new();
        for entity_ref in loaded.world().iter_entities() {
            if let Some(guid) = entity_ref.get::<EntityGuid>() {
                load_map.insert(entity_ref.id(), guid.0.as_u128());
            }
        }
        let loaded_registry = loaded.world().resource::<AppTypeRegistry>().0.clone();
        let loaded_registry = loaded_registry.read();
        let reg = loaded_registry
            .get(TypeId::of::<Follows>())
            .expect("Follows registered");
        let decoded = ReflectCodec::new(&loaded_registry)
            .entity_mapper(&mut load_map)
            .from_ron_typed(&mapped_ron, reg)
            .expect("deserialize with EntityIdMap");
        let remapped = decoded.downcast_ref::<Follows>().expect("decoded Follows");
        assert_eq!(remapped.target, Entity::PLACEHOLDER);
        assert_eq!(remapped.maybe, None);
        assert_eq!(remapped.extra, [Entity::PLACEHOLDER, kept_loaded]);
    }

    #[test]
    fn cyclic_parent_selection_is_refused_before_query_or_reference_clearing() {
        let mut app = app();
        let world = app.world_mut();
        let a = spawn(world, "A", None);
        let b = spawn(world, "B", Some(a));
        world.entity_mut(a).insert(ChildOf(b));
        let guard = spawn(world, "Guard", None);
        world.entity_mut(guard).insert(Follows {
            target: a,
            ..Follows::default()
        });
        let mut params = json!({"entities": [a.to_bits(), b.to_bits()]});
        let query = delete_referrers_method(world, &params).expect_err("invalid parent cycle");
        assert_eq!(
            query.data.expect("error data")["hierarchy_error"],
            "hierarchy_cycle"
        );
        let (_, delete) = crate::undo_agent::methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.delete")
            .expect("delete handler");
        params["clear_references"] = json!(true);
        let error = delete(world, &params).expect_err("refuse before clearing or despawning");
        assert_eq!(
            error.data.expect("error data")["hierarchy_error"],
            "hierarchy_cycle"
        );
        assert!(world.get_entity(a).is_ok() && world.get_entity(b).is_ok());
        assert_eq!(world.get::<Follows>(guard).expect("guard").target, a);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }
}
