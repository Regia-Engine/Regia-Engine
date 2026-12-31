// SPDX-License-Identifier: MPL-2.0
//! Apply and Revert for structural prefab-override rows (ADR-10465).
//!
//! A field row still goes through [`super::apply_rows`]'s existing call. A structural row writes
//! the added or removed component or child into the prefab document the "Apply to" target names
//! (temp file, then rename) and drops it from this instance's override record, or Revert undoes
//! only this instance. Other live instances of that prefab follow an Apply unless they already
//! override the same item. One row pushes one undo entry.

use std::collections::HashSet;
use std::path::PathBuf;

use regia_core::id::Guid;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, ReflectComponent};
use regia_ecs::serialize::ReflectCodec;
use regia_scene::format::{
    PrefabComponentAdd, PrefabComponentRemove, PrefabInstanceData, SceneAssetRef, SceneEntity, SceneFile,
};
use regia_scene::prefab::{
    AddedComponentEntry, PrefabInstance, PrefabLibrary, PrefabLink, RemovedComponentEntry, derived_guid,
};
use regia_scene::prefab_variant::PrefabVariantFile;
use regia_scene::prelude::{EntityGuid, SpawnOptions};

use super::{ApplyChoice, ApplyTarget, RowRef, edit_error, same_component, strip_dot};
use crate::command::{
    AddComponent, DespawnEntities, EditorCommand, RemoveComponent, StepFailure, resolve_entity,
};
use crate::file_swap::FileSwap;
use crate::inspector::EditError;

/// Which structural difference a [`RowRef`] names. `None` is a field row.
pub(super) enum Kind {
    /// `added_components` on `root` for `member`.
    AddedComponent {
        /// The instance whose list holds the entry.
        root: Entity,
        /// The live prefab entity that carries the component.
        member: Entity,
        /// Prefab-local id.
        local: u128,
        /// The component the row names.
        component: String,
    },
    /// `removed_components` on `root` for `member`.
    RemovedComponent {
        /// The instance whose list holds the entry.
        root: Entity,
        /// The live prefab entity the component was removed from.
        member: Entity,
        /// Prefab-local id.
        local: u128,
        /// The component the row names.
        component: String,
    },
    /// A scene entity parented under the instance with no [`PrefabLink`].
    AddedChild {
        /// The instance the child belongs to.
        root: Entity,
        /// The live added entity.
        child: Entity,
    },
    /// `removed_children` on `root`.
    RemovedChild {
        /// The instance whose list holds the id.
        root: Entity,
        /// Prefab-local id of the removed entity.
        local: u128,
    },
}

/// The structural row `row` addresses, or `None` when it is a field override.
pub(super) fn classify(world: &World, row: &RowRef) -> Option<Kind> {
    if row.component.is_empty() {
        return classify_child(world, row);
    }
    // A field path belongs to the field Apply. An empty path is the whole component, which is
    // also how an added or removed component is addressed.
    if !strip_dot(&row.path).is_empty() {
        return None;
    }
    let link = world.get::<PrefabLink>(row.entity)?;
    let local = link.local_id;
    let mut cursor = Some(row.entity);
    while let Some(at) = cursor {
        if let Some(instance) = world.get::<PrefabInstance>(at) {
            let field = instance.overrides.iter().any(|entry| {
                entry.target == local
                    && same_component(&entry.component, &row.component)
                    && strip_dot(&entry.path).is_empty()
            });
            if !field
                && instance
                    .added_components
                    .iter()
                    .any(|entry| entry.target == local && same_component(&entry.component, &row.component))
            {
                return Some(Kind::AddedComponent {
                    root: at,
                    member: row.entity,
                    local,
                    component: row.component.clone(),
                });
            }
            if !field
                && instance
                    .removed_components
                    .iter()
                    .any(|entry| entry.target == local && same_component(&entry.component, &row.component))
            {
                return Some(Kind::RemovedComponent {
                    root: at,
                    member: row.entity,
                    local,
                    component: row.component.clone(),
                });
            }
        }
        cursor = world.get::<ChildOf>(at).map(ChildOf::parent);
        if cursor == Some(at) {
            break;
        }
    }
    None
}

fn classify_child(world: &World, row: &RowRef) -> Option<Kind> {
    if let Ok(guid) = row.path.parse::<Guid>() {
        let local = guid.as_u128();
        if world
            .get::<PrefabInstance>(row.entity)
            .is_some_and(|instance| instance.removed_children.contains(&local))
        {
            return Some(Kind::RemovedChild {
                root: row.entity,
                local,
            });
        }
    }
    if world.get::<PrefabLink>(row.entity).is_some() || world.get::<PrefabInstance>(row.entity).is_some() {
        return None;
    }
    let root = super::authored_root(world, row.entity)?;
    Some(Kind::AddedChild {
        root,
        child: row.entity,
    })
}

/// Where Apply of a structural row may write, in picker order, and the default.
pub(super) fn targets(world: &World, anchor: Entity) -> (Vec<ApplyChoice>, Option<ApplyTarget>) {
    let Some(outer) = super::authored_root(world, anchor) else {
        return (Vec::new(), None);
    };
    let Some(outer_asset) = world
        .get::<PrefabInstance>(outer)
        .map(PrefabInstance::prefab_guid)
    else {
        return (Vec::new(), None);
    };
    let owning = if world.get::<PrefabInstance>(anchor).is_some() {
        anchor
    } else {
        super::nearest_root(world, anchor).unwrap_or(outer)
    };
    let mut choices = Vec::new();
    if owning != outer
        && let Some(asset) = world
            .get::<PrefabInstance>(owning)
            .map(PrefabInstance::prefab_guid)
        && let Some(file) = file_of(world, asset)
        && !crate::prefab_variant_edit::is_variant_path(&file)
    {
        choices.push(ApplyChoice {
            target: ApplyTarget::Nested,
            file,
        });
    }
    let mut default = None;
    if let Some(file) = file_of(world, outer_asset) {
        if crate::prefab_variant_edit::is_variant_path(&file) {
            choices.push(ApplyChoice {
                target: ApplyTarget::Variant,
                file,
            });
            default = Some(ApplyTarget::Variant);
            if let Some(base) = world
                .get_resource::<PrefabLibrary>()
                .and_then(|library| library.variant_chain(outer_asset).last().copied())
                && base != outer_asset
                && let Some(base_file) = file_of(world, base)
                && !crate::prefab_variant_edit::is_variant_path(&base_file)
            {
                choices.push(ApplyChoice {
                    target: ApplyTarget::Base,
                    file: base_file,
                });
            }
        } else {
            choices.push(ApplyChoice {
                target: ApplyTarget::Outer,
                file,
            });
            default = Some(ApplyTarget::Outer);
        }
    }
    choices.sort_by_key(|choice| {
        ApplyTarget::ALL
            .iter()
            .position(|target| *target == choice.target)
    });
    (choices, default)
}

/// Applies one structural row. The returned path is the prefab file written.
pub(super) fn apply_row(world: &mut World, row: &RowRef, kind: Kind) -> Result<Option<PathBuf>, EditError> {
    let anchor = match kind {
        Kind::AddedComponent { member, .. } | Kind::RemovedComponent { member, .. } => member,
        Kind::AddedChild { child, .. } => world.get::<ChildOf>(child).map(ChildOf::parent).unwrap_or(child),
        Kind::RemovedChild { root, .. } => root,
    };
    let (choices, default) = targets(world, anchor);
    let wanted = row.target.or(default);
    if wanted.is_some() && !choices.iter().any(|choice| Some(choice.target) == wanted) {
        let label = wanted.map_or("default", ApplyTarget::label).to_lowercase();
        return Err(edit_error(
            "apply_target_invalid",
            format!("this override cannot be applied to the {label}"),
        ));
    }
    let Some(choice) = choices.into_iter().find(|choice| Some(choice.target) == wanted) else {
        return Err(edit_error(
            "prefab_apply_failed",
            "the prefab has no file in the project",
        ));
    };
    let asset = asset_of(world, anchor, choice.target)
        .ok_or_else(|| edit_error("prefab_apply_failed", "the prefab file's asset is not loaded"))?;
    let plan = plan_apply(world, row, &kind, &choice.file, asset)?;
    commit(
        world,
        plan,
        &format!("Apply structural override to {}", choice.file.display()),
    )?;
    Ok(Some(choice.file))
}

/// Reverts one structural row on this instance. The prefab file is not written.
pub(super) fn revert_row(world: &mut World, kind: Kind) -> Result<Option<PathBuf>, EditError> {
    let plan = plan_revert(world, &kind)?;
    commit(world, plan, "Revert structural override")?;
    Ok(None)
}

fn asset_of(world: &World, anchor: Entity, target: ApplyTarget) -> Option<Guid> {
    let outer = super::authored_root(world, anchor)?;
    let outer_asset = world.get::<PrefabInstance>(outer)?.prefab_guid();
    let owning = if world.get::<PrefabInstance>(anchor).is_some() {
        anchor
    } else {
        super::nearest_root(world, anchor).unwrap_or(outer)
    };
    match target {
        ApplyTarget::Nested => world
            .get::<PrefabInstance>(owning)
            .map(PrefabInstance::prefab_guid),
        ApplyTarget::Outer | ApplyTarget::Variant => Some(outer_asset),
        ApplyTarget::Base => world
            .get_resource::<PrefabLibrary>()
            .and_then(|library| library.variant_chain(outer_asset).last().copied()),
    }
}

fn file_of(world: &World, asset: Guid) -> Option<PathBuf> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())?;
    crate::prefab_variant_edit::find_prefab_by_id(&root, asset)
}

/// One already-validated undo step, applied by [`commit`].
struct Plan {
    steps: Vec<Step>,
}

fn commit(world: &mut World, mut plan: Plan, label: &str) -> Result<(), EditError> {
    for done in 0..plan.steps.len() {
        // A panic takes the earlier steps back too, then goes on to whoever reports it.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            plan.steps[done].apply_first(world)
        }));
        if matches!(outcome, Ok(Ok(()))) {
            continue;
        }
        for step in plan.steps[..done].iter_mut().rev() {
            step.revert(world);
        }
        match outcome {
            Ok(result) => return result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
    let mut group = crate::command::CommandGroup::new(label);
    for step in plan.steps {
        group.push(step.into_command());
    }
    crate::undo_agent::push_discrete(world, Box::new(group));
    Ok(())
}

enum Step {
    Write(WriteDoc),
    Lists(SetStructural),
    Stamp(StampLink),
    Add(AddComponent),
    Remove(RemoveComponent),
    Spawn(FollowSpawn),
    Despawn(DespawnEntities),
    /// Despawn a prefab-internal child on other instances. A scene snapshot omits
    /// `PrefabLink` entities, so this restores them from the prefab records instead.
    Drop(DropFollowers),
}

impl Step {
    fn apply_first(&mut self, world: &mut World) -> Result<(), EditError> {
        match self {
            Self::Write(step) => step.try_apply(world),
            Self::Lists(step) => {
                step.apply_or_unwind(world);
                Ok(())
            }
            Self::Stamp(step) => {
                step.apply_or_unwind(world);
                Ok(())
            }
            Self::Add(step) => {
                step.apply_or_unwind(world);
                Ok(())
            }
            Self::Remove(step) => {
                step.apply_or_unwind(world);
                Ok(())
            }
            Self::Spawn(step) => step.try_apply(world),
            Self::Despawn(step) => step
                .try_apply(world)
                .map_err(|err| edit_error("prefab_apply_failed", err.reason)),
            Self::Drop(step) => {
                step.apply_or_unwind(world);
                Ok(())
            }
        }
    }

    fn revert(&mut self, world: &mut World) {
        match self {
            Self::Write(step) => step.revert(world),
            Self::Lists(step) => step.revert(world),
            Self::Stamp(step) => step.revert(world),
            Self::Add(step) => step.revert(world),
            Self::Remove(step) => step.revert(world),
            Self::Spawn(step) => step.revert(world),
            Self::Despawn(step) => step.revert(world),
            Self::Drop(step) => step.revert(world),
        }
    }

    fn into_command(self) -> Box<dyn EditorCommand> {
        match self {
            Self::Write(step) => Box::new(step),
            Self::Lists(step) => Box::new(step),
            Self::Stamp(step) => Box::new(step),
            Self::Add(step) => Box::new(step),
            Self::Remove(step) => Box::new(step),
            Self::Spawn(step) => Box::new(step),
            Self::Despawn(step) => Box::new(step),
            Self::Drop(step) => Box::new(step),
        }
    }
}

fn plan_apply(
    world: &mut World,
    row: &RowRef,
    kind: &Kind,
    path: &std::path::Path,
    asset: Guid,
) -> Result<Plan, EditError> {
    let old = regia_agent::confined_fs::read_to_string(path).map_err(|err| {
        edit_error(
            "prefab_apply_failed",
            format!("cannot read {}: {err}", path.display()),
        )
    })?;
    let mut steps = Vec::new();
    match kind {
        Kind::AddedComponent {
            root, member, local, ..
        } => {
            let full = full_path(world, &row.component)?;
            let text = component_ron(world, *member, &full)?;
            let new = patch_text(
                world,
                path,
                asset,
                &old,
                Patch::AddComponent {
                    target: Guid::from_u128(*local),
                    component: full.clone(),
                    value: text.clone(),
                    member: *member,
                    outer: super::authored_root(world, *member).unwrap_or(*root),
                },
            )?;
            steps.push(Step::Write(WriteDoc::new(path, asset, old, new)));
            steps.push(Step::Lists(clear_component(*root, *local, &row.component, true)));
            steps.extend(follow_component(
                world,
                asset,
                *root,
                *local,
                &full,
                true,
                Some(&text),
            )?);
        }
        Kind::RemovedComponent {
            root, member, local, ..
        } => {
            let full = full_path(world, &row.component)?;
            let new = patch_text(
                world,
                path,
                asset,
                &old,
                Patch::RemoveComponent {
                    target: Guid::from_u128(*local),
                    component: full.clone(),
                    member: *member,
                    outer: super::authored_root(world, *member).unwrap_or(*root),
                },
            )?;
            steps.push(Step::Write(WriteDoc::new(path, asset, old, new)));
            steps.push(Step::Lists(clear_component(*root, *local, &row.component, false)));
            steps.extend(follow_component(world, asset, *root, *local, &full, false, None)?);
        }
        Kind::AddedChild { root, child } => {
            let parent = parent_local(world, *child)?;
            let records = child_records(world, *child, parent)?;
            let new = patch_text(
                world,
                path,
                asset,
                &old,
                Patch::AddChildren {
                    records: records.clone(),
                    member: *child,
                    outer: super::authored_root(world, *child).unwrap_or(*root),
                },
            )?;
            steps.push(Step::Write(WriteDoc::new(path, asset, old, new)));
            for record in &records {
                let Some(live) = entity_with_guid(world, record.guid) else {
                    continue;
                };
                if live_under(world, *root, live) {
                    steps.push(Step::Stamp(StampLink {
                        entity: live.to_bits(),
                        old: world.get::<PrefabLink>(live).map(|link| link.local_id),
                        new: Some(record.guid.as_u128()),
                    }));
                }
            }
            if let Some(spawn) = follow_spawn(world, asset, *root, &records)? {
                steps.push(Step::Spawn(spawn));
            }
        }
        Kind::RemovedChild { root, local } => {
            let new = patch_text(
                world,
                path,
                asset,
                &old,
                Patch::RemoveChild {
                    local: Guid::from_u128(*local),
                    member: *root,
                    outer: super::authored_root(world, *root).unwrap_or(*root),
                },
            )?;
            steps.push(Step::Write(WriteDoc::new(path, asset, old, new)));
            steps.push(Step::Lists(clear_child(*root, *local)));
            let roots = follow_roots(world, asset, *root, *local);
            if !roots.is_empty() {
                let records = template_subtree(world, asset, *local, &[])?;
                steps.push(Step::Drop(DropFollowers {
                    roots,
                    records,
                    local: *local,
                }));
            }
        }
    }
    Ok(Plan { steps })
}

fn plan_revert(world: &mut World, kind: &Kind) -> Result<Plan, EditError> {
    let mut steps = Vec::new();
    match kind {
        Kind::AddedComponent {
            root,
            member,
            local,
            component,
        } => {
            let instance = world
                .get::<PrefabInstance>(*root)
                .cloned()
                .ok_or_else(|| edit_error("not_prefab_instance", "the instance root lost PrefabInstance"))?;
            let component = instance
                .added_components
                .iter()
                .find(|entry| entry.target == *local && same_component(&entry.component, component))
                .map(|entry| entry.component.clone())
                .ok_or_else(|| {
                    edit_error("override_absent", "that added component is not on this instance")
                })?;
            if let Ok(full) = full_path(world, &component)
                && let Ok(command) = RemoveComponent::capture(world, *member, &full)
            {
                steps.push(Step::Remove(command));
            }
            steps.push(Step::Lists(clear_component(*root, *local, &component, true)));
        }
        Kind::RemovedComponent {
            root,
            member,
            local,
            component,
        } => {
            let instance = world
                .get::<PrefabInstance>(*root)
                .cloned()
                .ok_or_else(|| edit_error("not_prefab_instance", "the instance root lost PrefabInstance"))?;
            let component = instance
                .removed_components
                .iter()
                .find(|entry| entry.target == *local && same_component(&entry.component, component))
                .map(|entry| entry.component.clone())
                .ok_or_else(|| {
                    edit_error(
                        "override_absent",
                        "that removed component is not on this instance",
                    )
                })?;
            let full = full_path(world, &component)?;
            let text = template_component(world, instance.prefab_guid(), *local, &full)?;
            let value = reflect_ron(world, &full, &text)?;
            let command = AddComponent::capture(world, *member, &full, value)
                .map_err(|err| edit_error("prefab_apply_failed", err.to_string()))?;
            steps.push(Step::Add(command));
            steps.push(Step::Lists(clear_component(*root, *local, &component, false)));
        }
        Kind::AddedChild { child, .. } => {
            steps.push(Step::Despawn(DespawnEntities {
                entities: vec![child.to_bits()],
                snapshot: None,
            }));
        }
        Kind::RemovedChild { root, local } => {
            let instance = world
                .get::<PrefabInstance>(*root)
                .cloned()
                .ok_or_else(|| edit_error("not_prefab_instance", "the instance root lost PrefabInstance"))?;
            if !instance.removed_children.contains(local) {
                return Err(edit_error(
                    "override_absent",
                    "that removed child is not on this instance",
                ));
            }
            let records =
                template_subtree(world, instance.prefab_guid(), *local, &instance.removed_children)?;
            let root_guid = world
                .get::<EntityGuid>(*root)
                .map(|guid| guid.0)
                .filter(|guid| !guid.is_nil())
                .ok_or_else(|| {
                    edit_error(
                        "prefab_apply_failed",
                        "the instance root has no EntityGuid, so a restored child would not keep a stable id",
                    )
                })?;
            steps.push(Step::Spawn(FollowSpawn::from_records(
                world, *root, root_guid, records,
            )?));
            steps.push(Step::Lists(clear_child(*root, *local)));
        }
    }
    if steps.is_empty() {
        return Err(edit_error(
            "override_absent",
            "nothing on this instance to revert",
        ));
    }
    Ok(Plan { steps })
}

fn clear_component(root: Entity, local: u128, component: &str, added: bool) -> SetStructural {
    SetStructural::drop_component(root, local, component, added)
}

fn clear_child(root: Entity, local: u128) -> SetStructural {
    SetStructural::drop_child(root, local)
}

/// `added` inserts `value_text` (the source member's component) on followers; otherwise it
/// removes the component. Followers that already have their own copy are skipped.
fn follow_component(
    world: &World,
    asset: Guid,
    source: Entity,
    local: u128,
    full: &str,
    added: bool,
    value_text: Option<&str>,
) -> Result<Vec<Step>, EditError> {
    let roots = followers(world, asset, source, local, Some(full), false);
    let mut steps = Vec::new();
    if added {
        let text = value_text
            .ok_or_else(|| edit_error("prefab_apply_failed", format!("{full} has no value to copy")))?;
        let template = reflect_ron(world, full, text)?;
        for root in roots {
            let Some(member) = find_local(world, root, local) else {
                continue;
            };
            if crate::command::read_property(world, member, full, "").is_ok() {
                continue;
            }
            let value = crate::command::clone_partial(template.as_ref())
                .map_err(|err| edit_error("prefab_apply_failed", format!("cannot copy {full}: {err}")))?;
            let command = AddComponent::capture(world, member, full, value)
                .map_err(|err| edit_error("prefab_apply_failed", err.to_string()))?;
            steps.push(Step::Add(command));
        }
    } else {
        for root in roots {
            let Some(member) = find_local(world, root, local) else {
                continue;
            };
            if let Ok(command) = RemoveComponent::capture(world, member, full) {
                steps.push(Step::Remove(command));
            }
        }
    }
    Ok(steps)
}

/// Instance roots that still have `local` live, with each root's `EntityGuid`.
fn follow_roots(world: &World, asset: Guid, source: Entity, local: u128) -> Vec<(u64, Guid)> {
    let mut roots = Vec::new();
    for root in followers(world, asset, source, local, None, true) {
        if find_local(world, root, local).is_none() {
            continue;
        }
        let Some(root_guid) = world.get::<EntityGuid>(root).map(|guid| guid.0) else {
            continue;
        };
        if root_guid.is_nil() {
            continue;
        }
        roots.push((root.to_bits(), root_guid));
    }
    roots
}

fn follow_spawn(
    world: &World,
    asset: Guid,
    source: Entity,
    records: &[SceneEntity],
) -> Result<Option<FollowSpawn>, EditError> {
    let local = records.first().map(|record| record.guid.as_u128()).unwrap_or(0);
    let mut spawns = Vec::new();
    for root in followers(world, asset, source, local, None, false) {
        if find_local(world, root, local).is_some() {
            continue;
        }
        let Some(root_guid) = world.get::<EntityGuid>(root).map(|guid| guid.0) else {
            continue;
        };
        if root_guid.is_nil() {
            continue;
        }
        spawns.push((root, root_guid));
    }
    if spawns.is_empty() {
        return Ok(None);
    }
    FollowSpawn::for_followers(world, spawns, records.to_vec()).map(Some)
}

fn followers(
    world: &World,
    asset: Guid,
    source: Entity,
    local: u128,
    component: Option<&str>,
    child: bool,
) -> Vec<Entity> {
    let library = world.get_resource::<PrefabLibrary>().cloned();
    // `World::query` needs `&mut World`. Planning only holds a shared borrow, so walk entities.
    let mut roots: Vec<Entity> = world
        .iter_entities()
        .filter_map(|entity| {
            let instance = entity.get::<PrefabInstance>()?;
            if entity.id() == source {
                return None;
            }
            let id = instance.prefab_guid();
            let follows = id == asset
                || library
                    .as_ref()
                    .is_some_and(|library| library.variant_chain(id).contains(&asset));
            if !follows {
                return None;
            }
            if let Some(library) = library.as_ref()
                && shadowed(library, id, asset, local, component, child)
            {
                return None;
            }
            if instance_blocks(instance, local, component, child) {
                return None;
            }
            Some(entity.id())
        })
        .collect();
    roots.sort_unstable();
    roots
}

fn shadowed(
    library: &PrefabLibrary,
    instance_asset: Guid,
    edited: Guid,
    local: u128,
    component: Option<&str>,
    child: bool,
) -> bool {
    if instance_asset == edited {
        return false;
    }
    let chain = library.variant_chain(instance_asset);
    let Some(pos) = chain.iter().position(|id| *id == edited) else {
        return false;
    };
    for id in &chain[..pos] {
        let Some(variant) = library.variant(*id) else {
            continue;
        };
        if child {
            if variant
                .edits
                .removed_children
                .iter()
                .any(|guid| guid.as_u128() == local)
                || variant
                    .edits
                    .added_children
                    .iter()
                    .any(|record| record.guid.as_u128() == local)
            {
                return true;
            }
        } else if let Some(component) = component {
            let added =
                variant.edits.added_components.iter().any(|entry| {
                    entry.target.as_u128() == local && same_component(&entry.component, component)
                });
            let removed =
                variant.edits.removed_components.iter().any(|entry| {
                    entry.target.as_u128() == local && same_component(&entry.component, component)
                });
            if added || removed {
                return true;
            }
        }
    }
    false
}

fn instance_blocks(instance: &PrefabInstance, local: u128, component: Option<&str>, child: bool) -> bool {
    if child {
        return instance.removed_children.contains(&local);
    }
    let Some(component) = component else {
        return false;
    };
    instance
        .added_components
        .iter()
        .any(|entry| entry.target == local && same_component(&entry.component, component))
        || instance
            .removed_components
            .iter()
            .any(|entry| entry.target == local && same_component(&entry.component, component))
}

enum Patch {
    AddComponent {
        target: Guid,
        component: String,
        value: String,
        member: Entity,
        outer: Entity,
    },
    RemoveComponent {
        target: Guid,
        component: String,
        member: Entity,
        outer: Entity,
    },
    AddChildren {
        records: Vec<SceneEntity>,
        member: Entity,
        outer: Entity,
    },
    RemoveChild {
        local: Guid,
        member: Entity,
        outer: Entity,
    },
}

fn patch_text(
    world: &World,
    path: &std::path::Path,
    asset: Guid,
    old: &str,
    patch: Patch,
) -> Result<String, EditError> {
    let new = if crate::prefab_variant_edit::is_variant_path(path) {
        let mut file = PrefabVariantFile::from_ron_str(old).map_err(|err| {
            edit_error(
                "prefab_apply_failed",
                format!("cannot parse {}: {err}", path.display()),
            )
        })?;
        patch_instance(&mut file.base, &patch)?;
        file.format_version = regia_scene::prefab_variant::PREFAB_VARIANT_FORMAT_VERSION;
        file.to_ron_string()
            .map_err(|err| edit_error("prefab_apply_failed", err.to_string()))?
    } else {
        let mut file = SceneFile::from_ron_str(old).map_err(|err| {
            edit_error(
                "prefab_apply_failed",
                format!("cannot parse {}: {err}", path.display()),
            )
        })?;
        patch_scene(world, &mut file, &patch)?;
        file.to_ron_string()
            .map_err(|err| edit_error("prefab_apply_failed", err.to_string()))?
    };
    bake_text(world, path, asset, &new)?;
    Ok(new)
}

fn patch_scene(world: &World, file: &mut SceneFile, patch: &Patch) -> Result<(), EditError> {
    match patch {
        Patch::AddComponent {
            target,
            component,
            value,
            member,
            outer,
        } => {
            if let Some(record) = file.entities.iter_mut().find(|record| record.guid == *target) {
                upsert_component(&mut record.components, component, value)?;
            } else {
                let holder = nest_holder(world, *member, *outer, file)?;
                let nested = nested_mut(file, holder)?;
                upsert_add(nested, *target, component, value)?;
            }
        }
        Patch::RemoveComponent {
            target,
            component,
            member,
            outer,
        } => {
            if let Some(record) = file.entities.iter_mut().find(|record| record.guid == *target) {
                record.components.retain(|key, _| !same_component(key, component));
            } else {
                let holder = nest_holder(world, *member, *outer, file)?;
                let nested = nested_mut(file, holder)?;
                nested.added_components.retain(|entry| {
                    !(entry.target == *target && same_component(&entry.component, component))
                });
                if !nested
                    .removed_components
                    .iter()
                    .any(|entry| entry.target == *target && same_component(&entry.component, component))
                {
                    nested.removed_components.push(PrefabComponentRemove {
                        target: *target,
                        component: component.clone(),
                    });
                }
            }
        }
        Patch::AddChildren {
            records,
            member,
            outer,
        } => {
            let parent_in_file = records.first().and_then(|record| record.parent);
            let direct = parent_in_file
                .is_some_and(|parent| file.entities.iter().any(|record| record.guid == parent))
                || records.iter().all(|record| record.parent.is_none());
            if direct {
                for record in records {
                    if let Some(existing) = file.entities.iter_mut().find(|item| item.guid == record.guid) {
                        *existing = record.clone();
                    } else {
                        file.entities.push(record.clone());
                    }
                }
            } else {
                let holder = nest_holder(world, *member, *outer, file)?;
                let nested = nested_mut(file, holder)?;
                for record in records {
                    nested.added_children.retain(|item| item.guid != record.guid);
                    nested.added_children.push(record.clone());
                }
            }
        }
        Patch::RemoveChild { local, member, outer } => {
            if file.entities.iter().any(|record| record.guid == *local) {
                let drop = subtree_ids(&file.entities, *local);
                file.entities.retain(|record| !drop.contains(&record.guid));
                for record in &mut file.entities {
                    scrub(record, &drop);
                }
            } else {
                let holder = nest_holder(world, *member, *outer, file)?;
                let nested = nested_mut(file, holder)?;
                if !nested.removed_children.contains(local) {
                    nested.removed_children.push(*local);
                }
                let drop = HashSet::from([*local]);
                nested
                    .added_children
                    .retain(|record| !drop.contains(&record.guid));
            }
        }
    }
    Ok(())
}

fn patch_instance(
    instance: &mut regia_scene::format::PrefabInstanceData,
    patch: &Patch,
) -> Result<(), EditError> {
    match patch {
        Patch::AddComponent {
            target,
            component,
            value,
            ..
        } => upsert_add(instance, *target, component, value)?,
        Patch::RemoveComponent {
            target, component, ..
        } => {
            instance
                .added_components
                .retain(|entry| !(entry.target == *target && same_component(&entry.component, component)));
            if !instance
                .removed_components
                .iter()
                .any(|entry| entry.target == *target && same_component(&entry.component, component))
            {
                instance.removed_components.push(PrefabComponentRemove {
                    target: *target,
                    component: component.clone(),
                });
            }
        }
        Patch::AddChildren { records, .. } => {
            for record in records {
                instance.added_children.retain(|item| item.guid != record.guid);
                instance.added_children.push(record.clone());
            }
        }
        Patch::RemoveChild { local, .. } => {
            if !instance.removed_children.contains(local) {
                instance.removed_children.push(*local);
            }
            instance.added_children.retain(|record| record.guid != *local);
        }
    }
    Ok(())
}

fn nested_mut(
    file: &mut SceneFile,
    holder: Guid,
) -> Result<&mut regia_scene::format::PrefabInstanceData, EditError> {
    file.entities
        .iter_mut()
        .find(|record| record.guid == holder)
        .and_then(|record| record.prefab_instance.as_mut())
        .ok_or_else(|| {
            edit_error(
                "prefab_apply_failed",
                format!("record {holder} holds no nested prefab"),
            )
        })
}

fn nest_holder(world: &World, member: Entity, outer: Entity, file: &SceneFile) -> Result<Guid, EditError> {
    let records: HashSet<Guid> = file
        .entities
        .iter()
        .filter(|record| record.prefab_instance.is_some())
        .map(|record| record.guid)
        .collect();
    let mut found = None;
    let mut cursor = member;
    for _ in 0..256 {
        if cursor == outer {
            break;
        }
        if let Some(link) = world.get::<PrefabLink>(cursor) {
            let guid = link.guid();
            if records.contains(&guid) {
                found = Some(guid);
            }
        }
        let Some(parent) = world.get::<ChildOf>(cursor).map(ChildOf::parent) else {
            break;
        };
        if parent == cursor {
            break;
        }
        cursor = parent;
    }
    found.ok_or_else(|| {
        edit_error(
            "prefab_apply_failed",
            "the entity is not in the prefab file or a prefab nested in it",
        )
    })
}

fn upsert_component(
    components: &mut std::collections::BTreeMap<String, Box<ron::value::RawValue>>,
    component: &str,
    value: &str,
) -> Result<(), EditError> {
    let raw = raw_ron(value)?;
    let old: Vec<String> = components
        .keys()
        .filter(|key| same_component(key, component))
        .cloned()
        .collect();
    for key in old {
        components.remove(&key);
    }
    components.insert(component.to_string(), raw);
    Ok(())
}

fn upsert_add(
    instance: &mut regia_scene::format::PrefabInstanceData,
    target: Guid,
    component: &str,
    value: &str,
) -> Result<(), EditError> {
    let raw = raw_ron(value)?;
    instance
        .added_components
        .retain(|entry| !(entry.target == target && same_component(&entry.component, component)));
    instance
        .removed_components
        .retain(|entry| !(entry.target == target && same_component(&entry.component, component)));
    instance.added_components.push(PrefabComponentAdd {
        target,
        component: component.to_string(),
        value: raw,
    });
    Ok(())
}

fn raw_ron(text: &str) -> Result<Box<ron::value::RawValue>, EditError> {
    ron::value::RawValue::from_ron(text.trim())
        .map(|raw| raw.to_owned())
        .map_err(|err| {
            edit_error(
                "prefab_apply_failed",
                format!("component value is not RON: {err}"),
            )
        })
}

fn subtree_ids(entities: &[SceneEntity], root: Guid) -> HashSet<Guid> {
    let mut drop = HashSet::from([root]);
    let mut grew = true;
    while grew {
        grew = false;
        for entity in entities {
            if let Some(parent) = entity.parent
                && drop.contains(&parent)
                && drop.insert(entity.guid)
            {
                grew = true;
            }
        }
    }
    drop
}

fn scrub(entity: &mut SceneEntity, drop: &HashSet<Guid>) {
    let Some(instance) = entity.prefab_instance.as_mut() else {
        return;
    };
    instance
        .added_children
        .retain(|child| !drop.contains(&child.guid));
    instance.removed_children.retain(|guid| !drop.contains(guid));
    for child in &mut instance.added_children {
        scrub(child, drop);
    }
}

/// The prefab-local id of the added child's parent. A parent with no [`PrefabLink`] (the instance
/// root, which holds the prefab's one root, or another added child) is refused with
/// `prefab_child_parent` (ADR-12418): Apply that added parent instead, which takes this child with it.
fn parent_local(world: &World, child: Entity) -> Result<Guid, EditError> {
    let missing = || {
        edit_error(
            "prefab_child_parent",
            "the added child's parent is not an entity of the prefab: apply its added parent (which takes \
             this child with it), or parent it under a prefab entity",
        )
    };
    let parent = world
        .get::<ChildOf>(child)
        .map(ChildOf::parent)
        .ok_or_else(missing)?;
    world
        .get::<PrefabLink>(parent)
        .map(|link| link.guid())
        .filter(|guid| !guid.is_nil())
        .ok_or_else(missing)
}

fn child_records(world: &mut World, child: Entity, parent: Guid) -> Result<Vec<SceneEntity>, EditError> {
    let child_guid = world
        .get::<EntityGuid>(child)
        .map(|guid| guid.0)
        .filter(|guid| !guid.is_nil())
        .ok_or_else(|| {
            edit_error(
                "prefab_apply_failed",
                "the added child has no EntityGuid, so it cannot become a prefab entity",
            )
        })?;
    let mut file = crate::command::subtree_snapshot(world, &[child.to_bits()]);
    let Some(record) = file.entities.iter_mut().find(|record| record.guid == child_guid) else {
        return Err(edit_error(
            "prefab_apply_failed",
            "the added child has no scene record",
        ));
    };
    record.parent = Some(parent);
    if file
        .entities
        .iter()
        .any(|record| record.prefab_instance.is_some())
    {
        // Writing a nested instance record into the prefab needs a nesting-cycle check first
        // (ADR-12418), so a subtree holding one is refused.
        return Err(edit_error(
            "prefab_child_nested",
            "an added child whose subtree instantiates a prefab cannot be applied: nested prefab \
             children are not written into a prefab yet",
        ));
    }
    Ok(file.entities)
}

fn bake_text(world: &World, path: &std::path::Path, asset: Guid, text: &str) -> Result<(), EditError> {
    if crate::prefab_variant_edit::is_variant_path(path) {
        PrefabVariantFile::from_ron_str(text).map_err(|err| {
            edit_error(
                "prefab_apply_failed",
                format!("the variant would not load: {err}"),
            )
        })?;
        return Ok(());
    }
    let file = SceneFile::from_ron_str(text)
        .map_err(|err| edit_error("prefab_apply_failed", format!("the prefab would not load: {err}")))?;
    let registry = world
        .get_resource::<AppTypeRegistry>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_apply_failed", "no type registry"))?;
    regia_scene::prefab::PrefabTemplate::from_scene_file(asset, &file, &registry.read())
        .map_err(|err| edit_error("prefab_apply_failed", format!("the prefab would not bake: {err}")))?;
    Ok(())
}

fn full_path(world: &World, component: &str) -> Result<String, EditError> {
    let registry = world
        .get_resource::<AppTypeRegistry>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_apply_failed", "no type registry"))?;
    let registry = registry.read();
    registry
        .get_with_short_type_path(component)
        .or_else(|| regia_core::brand::lookup_type_path(component, |path| registry.get_with_type_path(path)))
        .map(|registration| registration.type_info().type_path().to_string())
        .ok_or_else(|| edit_error("path_unknown", format!("no reflected component {component}")))
}

fn component_ron(world: &World, entity: Entity, component: &str) -> Result<String, EditError> {
    let value = crate::command::read_property(world, entity, component, "").map_err(|err| {
        edit_error(
            "prefab_apply_failed",
            format!("the instance no longer has {component}: {err}"),
        )
    })?;
    let registry = world
        .get_resource::<AppTypeRegistry>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_apply_failed", "no type registry"))?;
    let text = ReflectCodec::new(&registry.read())
        .to_ron_typed(value.as_ref())
        .map_err(|err| edit_error("prefab_apply_failed", err.to_string()))?;
    Ok(text.trim().to_string())
}

fn reflect_ron(world: &World, component: &str, text: &str) -> Result<Box<dyn PartialReflect>, EditError> {
    let registry = world
        .get_resource::<AppTypeRegistry>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_apply_failed", "no type registry"))?;
    let registry = registry.read();
    let registration = registry
        .get_with_short_type_path(component)
        .or_else(|| regia_core::brand::lookup_type_path(component, |path| registry.get_with_type_path(path)))
        .ok_or_else(|| edit_error("path_unknown", format!("no reflected component {component}")))?;
    if registration.data::<ReflectComponent>().is_none() {
        return Err(edit_error(
            "path_unknown",
            format!("{component} is not a component"),
        ));
    }
    let value = ReflectCodec::new(&registry)
        .from_ron_typed(text, registration)
        .map_err(|err| {
            edit_error(
                "prefab_apply_failed",
                format!("the prefab's {component} does not parse: {err}"),
            )
        })?;
    Ok(value.into_partial_reflect())
}

fn template_component(world: &World, asset: Guid, local: u128, component: &str) -> Result<String, EditError> {
    let path = file_of(world, asset)
        .ok_or_else(|| edit_error("prefab_apply_failed", "the prefab has no file in the project"))?;
    let text = regia_agent::confined_fs::read_to_string(&path).map_err(|err| {
        edit_error(
            "prefab_apply_failed",
            format!("cannot read {}: {err}", path.display()),
        )
    })?;
    if crate::prefab_variant_edit::is_variant_path(&path) {
        return resolved_component(world, asset, local, component);
    }
    let file = SceneFile::from_ron_str(&text).map_err(|err| {
        edit_error(
            "prefab_apply_failed",
            format!("cannot parse {}: {err}", path.display()),
        )
    })?;
    let record = file
        .entities
        .iter()
        .find(|record| record.guid.as_u128() == local)
        .ok_or_else(|| {
            edit_error(
                "prefab_template_missing",
                format!("the prefab has no entity {}", Guid::from_u128(local)),
            )
        })?;
    record
        .components
        .iter()
        .find(|(key, _)| same_component(key, component))
        .map(|(_, raw)| raw.get_ron().trim().to_string())
        .ok_or_else(|| {
            edit_error(
                "prefab_template_missing",
                format!("the prefab entity has no {component}"),
            )
        })
}

/// `asset` instantiated from the loaded templates into a scratch world, with the instance root and
/// its live entities by prefab-local id: what a variant resolves to over its base chain. The live scene and the files are
/// not touched.
fn instantiated(
    world: &World,
    asset: Guid,
) -> Result<(World, Entity, regia_scene::prefab::Instantiation), EditError> {
    let library = world
        .get_resource::<PrefabLibrary>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_template_missing", "no prefab library"))?;
    let registry = world
        .get_resource::<AppTypeRegistry>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_apply_failed", "no type registry"))?;
    let mut scratch = World::new();
    scratch.insert_resource(library);
    scratch.insert_resource(registry);
    // instantiate_prefab derives member guids from the root's, which must not be nil.
    let root = scratch.spawn(EntityGuid(Guid::from_u128(1))).id();
    let made = regia_scene::prefab::instantiate_prefab(
        &mut scratch,
        &PrefabInstanceData::plain(SceneAssetRef(asset)),
        root,
        &SpawnOptions::default(),
        0,
    )
    .map_err(|err| {
        edit_error(
            "prefab_template_missing",
            format!("the variant does not resolve: {err}"),
        )
    })?;
    Ok((scratch, root, made))
}

/// The RON of `component` on the prefab-local entity `local` as instantiating `asset` resolves it:
/// for a variant, its own edits over its base chain (ADR-12418). The variant file stores only the
/// edits, so the value comes from [`instantiated`].
fn resolved_component(world: &World, asset: Guid, local: u128, component: &str) -> Result<String, EditError> {
    let (scratch, _, made) = instantiated(world, asset)?;
    let member = made.locals.get(&Guid::from_u128(local)).copied().ok_or_else(|| {
        edit_error(
            "prefab_template_missing",
            format!("the prefab has no entity {}", Guid::from_u128(local)),
        )
    })?;
    component_ron(&scratch, member, component).map_err(|_| {
        edit_error(
            "prefab_template_missing",
            format!("the resolved prefab entity has no {component}"),
        )
    })
}

/// The records of the variant `asset` as its base chain resolves it, keyed by prefab-local id like the
/// records of a prefab file. An entity that nests another prefab is listed without that prefab's
/// entities, as in a prefab file.
fn resolved_records(world: &World, asset: Guid) -> Result<Vec<SceneEntity>, EditError> {
    let (mut scratch, root, _) = instantiated(world, asset)?;
    let children = |world: &World, entity: Entity| -> Vec<Entity> {
        world
            .get::<Children>(entity)
            .map(|children| children.iter().collect())
            .unwrap_or_default()
    };
    let mut members: Vec<(Entity, Guid, Option<Guid>)> = Vec::new();
    let mut pending: Vec<(Entity, Option<Guid>)> = children(&scratch, root)
        .into_iter()
        .map(|entity| (entity, None))
        .collect();
    while let Some((entity, parent)) = pending.pop() {
        let Some(id) = scratch.get::<PrefabLink>(entity).map(PrefabLink::guid) else {
            continue;
        };
        members.push((entity, id, parent));
        if scratch.get::<PrefabInstance>(entity).is_none() {
            pending.extend(
                children(&scratch, entity)
                    .into_iter()
                    .map(|child| (child, Some(id))),
            );
        }
    }
    // A snapshot leaves prefab-internal entities out, so the members become plain scene entities
    // under their local ids.
    for (entity, id, _) in &members {
        scratch
            .entity_mut(*entity)
            .remove::<(PrefabLink, PrefabInstance)>()
            .insert(EntityGuid(*id));
    }
    let bits: Vec<u64> = members.iter().map(|(entity, ..)| entity.to_bits()).collect();
    let mut records = crate::command::subtree_snapshot(&mut scratch, &bits).entities;
    for record in &mut records {
        record.parent = members
            .iter()
            .find(|(_, id, _)| *id == record.guid)
            .and_then(|(.., parent)| *parent);
    }
    Ok(records)
}

fn template_subtree(
    world: &World,
    asset: Guid,
    local: u128,
    removed: &[u128],
) -> Result<Vec<SceneEntity>, EditError> {
    let path = file_of(world, asset)
        .ok_or_else(|| edit_error("prefab_apply_failed", "the prefab has no file in the project"))?;
    let text = regia_agent::confined_fs::read_to_string(&path).map_err(|err| {
        edit_error(
            "prefab_apply_failed",
            format!("cannot read {}: {err}", path.display()),
        )
    })?;
    let entities = if crate::prefab_variant_edit::is_variant_path(&path) {
        resolved_records(world, asset)?
    } else {
        SceneFile::from_ron_str(&text)
            .map_err(|err| {
                edit_error(
                    "prefab_apply_failed",
                    format!("cannot parse {}: {err}", path.display()),
                )
            })?
            .entities
    };
    let root = Guid::from_u128(local);
    if !entities.iter().any(|record| record.guid == root) {
        return Err(edit_error(
            "prefab_template_missing",
            format!("the prefab has no entity {root}"),
        ));
    }
    let mut skip: HashSet<Guid> = removed
        .iter()
        .copied()
        .filter(|id| *id != local)
        .map(Guid::from_u128)
        .collect();
    // A removed descendant takes its own subtree with it.
    let mut grew = true;
    while grew {
        grew = false;
        for record in &entities {
            if let Some(parent) = record.parent
                && skip.contains(&parent)
                && skip.insert(record.guid)
            {
                grew = true;
            }
        }
    }
    let keep = subtree_ids(&entities, root);
    let records: Vec<SceneEntity> = entities
        .into_iter()
        .filter(|record| keep.contains(&record.guid) && !skip.contains(&record.guid))
        .collect();
    if records.is_empty() {
        return Err(edit_error(
            "prefab_template_missing",
            format!("the prefab has no entity {root}"),
        ));
    }
    Ok(records)
}

fn entity_with_guid(world: &World, guid: Guid) -> Option<Entity> {
    // `World::query` needs `&mut World`. Callers hold a shared borrow while they plan.
    world.iter_entities().find_map(|entity| {
        entity
            .get::<EntityGuid>()
            .is_some_and(|id| id.0 == guid)
            .then(|| entity.id())
    })
}

fn live_under(world: &World, root: Entity, entity: Entity) -> bool {
    let mut cursor = Some(entity);
    for _ in 0..256 {
        let Some(at) = cursor else {
            return false;
        };
        if at == root {
            return true;
        }
        cursor = world.get::<ChildOf>(at).map(ChildOf::parent);
    }
    false
}

fn find_local(world: &World, root: Entity, local: u128) -> Option<Entity> {
    let mut stack = vec![root];
    let mut seen = HashSet::new();
    while let Some(at) = stack.pop() {
        if !seen.insert(at) || seen.len() > 65_536 {
            continue;
        }
        if at != root
            && world
                .get::<PrefabLink>(at)
                .is_some_and(|link| link.local_id == local)
        {
            return Some(at);
        }
        if let Some(children) = world.get::<Children>(at) {
            stack.extend(children.iter());
        }
    }
    None
}

/// Writes a prefab or variant file and registers it again. Undo writes the previous bytes. A step
/// refuses when the file changed on disk since.
struct WriteDoc {
    file: FileSwap,
    asset: Guid,
}

impl WriteDoc {
    fn new(path: &std::path::Path, asset: Guid, old: String, new: String) -> Self {
        Self {
            file: FileSwap::new(path, Some(old.into_bytes()), Some(new.into_bytes())),
            asset,
        }
    }

    fn try_apply(&mut self, world: &mut World) -> Result<(), EditError> {
        self.write(world, false)
    }

    /// Whether the text a step writes bakes, then the file part of the step.
    fn prepare(&mut self, world: &World, undo: bool) -> Result<(), StepFailure> {
        bake_text(world, self.file.path(), self.asset, self.file.text(undo))
            .map_err(|err| StepFailure::new(err.to_string()))?;
        self.file.prepare(undo)
    }

    /// Writes one side of the edit after it bakes. A register failure puts the other side back so
    /// the document and the library do not diverge.
    fn write(&mut self, world: &mut World, undo: bool) -> Result<(), EditError> {
        bake_text(world, self.file.path(), self.asset, self.file.text(undo))?;
        self.file
            .step(undo)
            .map_err(|err| edit_error("prefab_apply_failed", err))?;
        self.note(world, undo);
        if let Err(err) = crate::prefab_variant_edit::register_prefab_file(world, self.file.path()) {
            match self.file.step(!undo) {
                Ok(()) => {
                    self.note(world, !undo);
                    if let Err(restore) =
                        crate::prefab_variant_edit::register_prefab_file(world, self.file.path())
                    {
                        tracing::error!(
                            target: "regia_editor",
                            "structural apply could not re-register {}: {restore}",
                            self.file.path().display()
                        );
                    }
                }
                Err(restore) => {
                    tracing::error!(
                        target: "regia_editor",
                        "structural apply could not restore {}: {restore}",
                        self.file.path().display()
                    );
                }
            }
            return Err(edit_error("prefab_apply_failed", err.to_string()));
        }
        Ok(())
    }

    fn note(&self, world: &mut World, undo: bool) {
        world
            .get_resource_or_insert_with(crate::prefab_link::PrefabWriteEcho::default)
            .note(self.file.path(), self.file.text(undo));
    }
}

impl EditorCommand for WriteDoc {
    fn prepare_apply(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.prepare(world, false)
    }

    fn prepare_revert(&mut self, world: &mut World) -> Result<(), StepFailure> {
        self.prepare(world, true)
    }

    fn unprepare(&mut self) {
        self.file.cancel();
    }

    fn apply(&mut self, world: &mut World) {
        if let Err(err) = self.write(world, false) {
            tracing::error!(target: "regia_editor", "redo structural apply to {}: {err}", self.file.path().display());
        }
    }

    fn revert(&mut self, world: &mut World) {
        if let Err(err) = self.write(world, true) {
            tracing::error!(target: "regia_editor", "undo structural apply to {}: {err}", self.file.path().display());
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Write {}", self.file.path().display())
    }
}

/// Which structural list entry the first apply drops. Field overrides stay put.
enum ListEdit {
    Added { local: u128, component: String },
    Removed { local: u128, component: String },
    Child { local: u128 },
}

/// Replaces the structural lists of one [`PrefabInstance`]. Field overrides stay put.
struct SetStructural {
    root: u64,
    edit: ListEdit,
    old_added: Vec<AddedComponentEntry>,
    new_added: Vec<AddedComponentEntry>,
    old_removed: Vec<RemovedComponentEntry>,
    new_removed: Vec<RemovedComponentEntry>,
    old_children: Vec<u128>,
    new_children: Vec<u128>,
    prepared: bool,
}

impl SetStructural {
    fn drop_component(root: Entity, local: u128, component: &str, added: bool) -> Self {
        let edit = if added {
            ListEdit::Added {
                local,
                component: component.to_string(),
            }
        } else {
            ListEdit::Removed {
                local,
                component: component.to_string(),
            }
        };
        Self::new(root, edit)
    }

    fn drop_child(root: Entity, local: u128) -> Self {
        Self::new(root, ListEdit::Child { local })
    }

    fn new(root: Entity, edit: ListEdit) -> Self {
        Self {
            root: root.to_bits(),
            edit,
            old_added: Vec::new(),
            new_added: Vec::new(),
            old_removed: Vec::new(),
            new_removed: Vec::new(),
            old_children: Vec::new(),
            new_children: Vec::new(),
            prepared: false,
        }
    }

    /// Copies the live lists and drops the named entry. The world is still the pre-image: the
    /// file write does not touch these lists.
    fn prepare(&mut self, world: &World) {
        let Some(entity) = resolve_entity(world, self.root) else {
            return;
        };
        let Some(instance) = world.get::<PrefabInstance>(entity) else {
            return;
        };
        self.old_added.clone_from(&instance.added_components);
        self.old_removed.clone_from(&instance.removed_components);
        self.old_children.clone_from(&instance.removed_children);
        self.new_added.clone_from(&self.old_added);
        self.new_removed.clone_from(&self.old_removed);
        self.new_children.clone_from(&self.old_children);
        match &self.edit {
            ListEdit::Added { local, component } => {
                self.new_added
                    .retain(|entry| !(entry.target == *local && same_component(&entry.component, component)));
            }
            ListEdit::Removed { local, component } => {
                self.new_removed
                    .retain(|entry| !(entry.target == *local && same_component(&entry.component, component)));
            }
            ListEdit::Child { local } => {
                self.new_children.retain(|id| id != local);
            }
        }
        self.prepared = true;
    }

    fn write(
        world: &mut World,
        bits: u64,
        added: &[AddedComponentEntry],
        removed: &[RemovedComponentEntry],
        children: &[u128],
    ) {
        let Some(entity) = resolve_entity(world, bits) else {
            return;
        };
        let Some(mut instance) = world.get_mut::<PrefabInstance>(entity) else {
            return;
        };
        instance.added_components.clear();
        instance.added_components.extend_from_slice(added);
        instance.removed_components.clear();
        instance.removed_components.extend_from_slice(removed);
        instance.removed_children.clear();
        instance.removed_children.extend_from_slice(children);
    }
}

impl EditorCommand for SetStructural {
    fn apply(&mut self, world: &mut World) {
        if !self.prepared {
            self.prepare(world);
        }
        if !self.prepared {
            return;
        }
        Self::write(
            world,
            self.root,
            &self.new_added,
            &self.new_removed,
            &self.new_children,
        );
    }

    fn revert(&mut self, world: &mut World) {
        Self::write(
            world,
            self.root,
            &self.old_added,
            &self.old_removed,
            &self.old_children,
        );
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Update prefab structural overrides".to_string()
    }
}

/// Inserts or clears [`PrefabLink`] on one entity. The entity's [`EntityGuid`] stays.
struct StampLink {
    entity: u64,
    old: Option<u128>,
    new: Option<u128>,
}

impl StampLink {
    fn set(world: &mut World, bits: u64, link: Option<u128>) {
        let Some(entity) = resolve_entity(world, bits) else {
            return;
        };
        let Ok(mut entity) = world.get_entity_mut(entity) else {
            return;
        };
        match link {
            Some(local_id) => {
                entity.insert(PrefabLink { local_id });
            }
            None => {
                entity.remove::<PrefabLink>();
            }
        }
    }
}

impl EditorCommand for StampLink {
    fn apply(&mut self, world: &mut World) {
        Self::set(world, self.entity, self.new);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, self.entity, self.old);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Link prefab child".to_string()
    }
}

/// Removes a prefab-internal child from other instances and puts it back from the prefab
/// records. `DespawnEntities` cannot: `snapshot_scene` does not write `PrefabLink` entities.
struct DropFollowers {
    roots: Vec<(u64, Guid)>,
    records: Vec<SceneEntity>,
    local: u128,
}

impl EditorCommand for DropFollowers {
    fn apply(&mut self, world: &mut World) {
        for (bits, _) in &self.roots {
            let Some(root) = resolve_entity(world, *bits) else {
                continue;
            };
            let Some(member) = find_local(world, root, self.local) else {
                continue;
            };
            if let Ok(entity) = world.get_entity_mut(member) {
                entity.despawn();
            }
        }
    }

    fn revert(&mut self, world: &mut World) {
        let mut spawn = FollowSpawn {
            roots: self.roots.clone(),
            records: self.records.clone(),
            spawned: Vec::new(),
        };
        if let Err(err) = spawn.try_apply(world) {
            tracing::error!(target: "regia_editor", "undo structural despawn: {err}");
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Remove prefab child from other instances".to_string()
    }
}

/// Spawns prefab-internal copies of scene records under other instances (or restores one).
struct FollowSpawn {
    /// `(instance root bits, that root's EntityGuid)`.
    roots: Vec<(u64, Guid)>,
    records: Vec<SceneEntity>,
    /// Derived guids already spawned, so a redo uses the same ids.
    spawned: Vec<Guid>,
}

impl FollowSpawn {
    fn from_records(
        world: &World,
        root: Entity,
        root_guid: Guid,
        records: Vec<SceneEntity>,
    ) -> Result<Self, EditError> {
        let _ = world;
        Ok(Self {
            roots: vec![(root.to_bits(), root_guid)],
            records,
            spawned: Vec::new(),
        })
    }

    fn for_followers(
        world: &World,
        roots: Vec<(Entity, Guid)>,
        records: Vec<SceneEntity>,
    ) -> Result<Self, EditError> {
        let _ = world;
        Ok(Self {
            roots: roots
                .into_iter()
                .map(|(entity, guid)| (entity.to_bits(), guid))
                .collect(),
            records,
            spawned: Vec::new(),
        })
    }

    fn try_apply(&mut self, world: &mut World) -> Result<(), EditError> {
        if !self.spawned.is_empty()
            && self
                .spawned
                .iter()
                .all(|guid| entity_with_guid(world, *guid).is_some())
        {
            return Ok(());
        }
        let records = topo(&self.records);
        let mut spawned = Vec::new();
        for index in 0..self.roots.len() {
            let (bits, root_guid) = self.roots[index];
            let Some(root) = resolve_entity(world, bits) else {
                continue;
            };
            let level = world.get::<regia_scene::level::LevelMember>(root).copied();
            let persistent = world.get::<regia_scene::level::Persistent>(root).is_some();
            let mut made: Vec<(Guid, Entity)> = Vec::new();
            for record in &records {
                let derived = derived_guid(root_guid, record.guid.as_u128());
                if entity_with_guid(world, derived).is_some() {
                    continue;
                }
                let parent = record.parent.and_then(|parent| {
                    made.iter()
                        .find(|(guid, _)| *guid == parent)
                        .map(|(_, entity)| *entity)
                        .or_else(|| find_local(world, root, parent.as_u128()))
                });
                let parent = parent.unwrap_or(root);
                let mut spawned_entity = world.spawn((
                    PrefabLink {
                        local_id: record.guid.as_u128(),
                    },
                    EntityGuid(derived),
                    ChildOf(parent),
                ));
                if let Some(name) = &record.name {
                    spawned_entity.insert(regia_scene::components::Name::new(name.as_str()));
                }
                if let Some(level) = level {
                    spawned_entity.insert(level);
                }
                if persistent {
                    spawned_entity.insert(regia_scene::level::Persistent);
                }
                let entity = spawned_entity.id();
                made.push((record.guid, entity));
                spawned.push(derived);
                for (type_path, raw) in &record.components {
                    if let Err(err) = insert_ron(world, entity, type_path, raw.get_ron()) {
                        tracing::warn!(target: "regia_editor", "structural spawn skipped {type_path}: {err}");
                    }
                }
            }
        }
        if self.spawned.is_empty() {
            self.spawned = spawned;
        }
        Ok(())
    }

    fn revert(&mut self, world: &mut World) {
        let mut doomed = Vec::new();
        for guid in &self.spawned {
            if let Some(entity) = entity_with_guid(world, *guid) {
                doomed.push(entity);
            }
        }
        for entity in doomed {
            if let Ok(entity) = world.get_entity_mut(entity) {
                entity.despawn();
            }
        }
    }
}

impl EditorCommand for FollowSpawn {
    fn apply(&mut self, world: &mut World) {
        if let Err(err) = self.try_apply(world) {
            tracing::error!(target: "regia_editor", "redo structural spawn: {err}");
        }
    }

    fn revert(&mut self, world: &mut World) {
        self.revert(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Spawn prefab child".to_string()
    }
}

fn topo(records: &[SceneEntity]) -> Vec<SceneEntity> {
    let ids: HashSet<Guid> = records.iter().map(|record| record.guid).collect();
    let mut pending: Vec<SceneEntity> = records.to_vec();
    let mut out = Vec::new();
    while !pending.is_empty() {
        let ready: Vec<SceneEntity> = pending
            .iter()
            .filter(|record| {
                record.parent.is_none_or(|parent| {
                    !ids.contains(&parent) || out.iter().any(|done: &SceneEntity| done.guid == parent)
                })
            })
            .cloned()
            .collect();
        if ready.is_empty() {
            out.extend(pending);
            break;
        }
        let ready_ids: HashSet<Guid> = ready.iter().map(|record| record.guid).collect();
        pending.retain(|record| !ready_ids.contains(&record.guid));
        out.extend(ready);
    }
    out
}

fn insert_ron(world: &mut World, entity: Entity, type_path: &str, text: &str) -> Result<(), EditError> {
    let value = reflect_ron(world, type_path, text)?;
    let registry = world
        .get_resource::<AppTypeRegistry>()
        .cloned()
        .ok_or_else(|| edit_error("prefab_apply_failed", "no type registry"))?;
    let registry = registry.read();
    let data = registry
        .get_with_type_path(type_path)
        .or_else(|| regia_core::brand::lookup_type_path(type_path, |path| registry.get_with_type_path(path)))
        .and_then(|registration| registration.data::<ReflectComponent>().cloned())
        .ok_or_else(|| edit_error("path_unknown", format!("no reflected component {type_path}")))?;
    let Ok(mut entity) = world.get_entity_mut(entity) else {
        return Err(edit_error("not_found", "the entity disappeared while spawning"));
    };
    data.insert(&mut entity, value.as_ref(), &registry);
    Ok(())
}
