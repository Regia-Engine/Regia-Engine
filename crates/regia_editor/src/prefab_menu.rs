// SPDX-License-Identifier: MPL-2.0
//! The menu bar's Prefab menu (ADR-13419): the prefab actions on the selection, grouped in one
//! place. Each item is a palette command, so the menu, the palette and an agent
//! (`editor.command { run }`) run the same code:
//!
//! | Item | Command | What it does |
//! |---|---|---|
//! | Create prefab from selection… | `prefab.create` | Opens the Create prefab dialog for the selected entities |
//! | Open prefab | `prefab.open` | Opens the selected instance's prefab file in prefab edit mode |
//! | Apply all overrides | `prefab.apply_all` | Writes every override row of the selected instance (field, added and removed components and children) into its prefab, one undo step |
//! | Revert all overrides | `prefab.revert_all` | Puts the prefab's values back on the selected instance, one undo step |
//! | Break prefab link | `prefab.break_link` | Turns the selected instance into plain entities, one undo step |
//! | Create variant… | `prefab.create_variant` | Opens the Create variant dialog for the one selected instance |
//!
//! The instance items act on the selection's primary entity (else its first): an instance root or
//! any entity inside a level-authored instance. They are greyed out while that entity is not in
//! one, and the command answers a hint instead of acting.

use regia_ecs::prelude::*;

use crate::agent_parity::{self as parity, ActionPath, EditorAction};

/// The menu's items, in menu order (a separator follows the second and the fourth).
pub const ITEMS: [&EditorAction; 6] = [
    &parity::PREFAB_MENU_CREATE,
    &parity::PREFAB_MENU_OPEN,
    &parity::PREFAB_MENU_APPLY_ALL,
    &parity::PREFAB_MENU_REVERT_ALL,
    &parity::PREFAB_MENU_BREAK_LINK,
    &parity::PREFAB_MENU_CREATE_VARIANT,
];

/// A pending request to open the Create prefab dialog for these entities (Prefab ▸ Create prefab
/// from selection…). The shell's windows pass takes it on its next draw.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct CreatePrefabRequest {
    /// The entities the prefab is made from.
    pub entities: Vec<Entity>,
}

/// Takes the pending Create prefab request, if any.
pub fn take_create_request(world: &mut World) -> Option<Vec<Entity>> {
    world
        .remove_resource::<CreatePrefabRequest>()
        .map(|request| request.entities)
}

/// The entity the instance items act on: the selection's primary, else its first entity.
fn target(world: &World) -> Option<Entity> {
    world
        .get_resource::<crate::selection::Selection>()
        .and_then(|selection| {
            selection
                .primary()
                .or_else(|| selection.entities().first().copied())
        })
}

/// Whether a prefab is open in prefab edit mode.
fn editing_prefab(world: &World) -> bool {
    world
        .get_resource::<crate::prefab_edit::PrefabEditMode>()
        .is_some_and(|mode| mode.editing().is_some())
}

/// Whether the selected instance has an override row Apply or Revert can take.
fn has_overrides(world: &World, entity: Entity) -> bool {
    crate::prefab_overrides_panel::override_rows(world, entity).is_ok_and(|list| {
        list.rows
            .iter()
            .any(crate::prefab_overrides_panel::OverrideRow::editable)
    })
}

/// Whether the Prefab menu item `action_id` (`prefab_menu.*`) can run on the current selection.
/// Reads the world only (no file IO): the menu asks every time it draws.
#[must_use]
pub fn enabled(world: &World, action_id: &str) -> bool {
    let target = target(world);
    let in_instance = |entity: Entity| crate::prefab_edit::authored_root_of(world, entity).is_some();
    match action_id {
        "prefab_menu.create" => {
            target.is_some()
                && world
                    .get_resource::<crate::agent_ext::EditorProject>()
                    .is_some_and(|project| project.root.is_some())
        }
        "prefab_menu.open" => target.is_some_and(in_instance) && !editing_prefab(world),
        "prefab_menu.apply_all" | "prefab_menu.revert_all" => {
            target.is_some_and(|entity| in_instance(entity) && has_overrides(world, entity))
        }
        "prefab_menu.break_link" => {
            target.is_some_and(|entity| crate::prefab_link::outer_root(world, entity).is_some())
        }
        "prefab_menu.create_variant" => {
            world
                .get_resource::<crate::selection::Selection>()
                .is_some_and(|selection| match selection.entities() {
                    [entity] => world
                        .get::<regia_scene::prefab::PrefabInstance>(*entity)
                        .is_some(),
                    _ => false,
                })
        }
        _ => false,
    }
}

/// `n` with the singular or plural of `noun` (`entity`/`entities`, `override`/`overrides`).
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

const SELECT_INSTANCE: &str = "Select a prefab instance first";

/// Runs the Prefab menu command `command` (`prefab.create`, `prefab.open`, `prefab.apply_all`,
/// `prefab.revert_all`, `prefab.break_link`, `prefab.create_variant`) on the selection and
/// answers the status line. The command palette dispatches these ids here.
pub fn run(world: &mut World, command: &str) -> String {
    let _span = tracing::trace_span!("prefab_menu_run", command).entered();
    match command {
        "prefab.create" => create(world),
        "prefab.open" => open(world),
        "prefab.apply_all" => apply_or_revert_all(world, true),
        "prefab.revert_all" => apply_or_revert_all(world, false),
        "prefab.break_link" => break_link(world),
        "prefab.create_variant" => crate::prefab_variant_edit::request_dialog_for_selection(world),
        other => format!("{other} is not a Prefab menu command"),
    }
}

fn create(world: &mut World) -> String {
    let entities = world
        .get_resource::<crate::selection::Selection>()
        .map(|selection| selection.entities().to_vec())
        .unwrap_or_default();
    if entities.is_empty() {
        return "Select the entities to make a prefab from first".to_owned();
    }
    if !world
        .get_resource::<crate::agent_ext::EditorProject>()
        .is_some_and(|project| project.root.is_some())
    {
        return "Open a project first: a prefab is saved under its assets folder".to_owned();
    }
    let message = format!(
        "Create prefab from {}",
        count(entities.len(), "entity", "entities")
    );
    world.insert_resource(CreatePrefabRequest { entities });
    message
}

fn open(world: &mut World) -> String {
    let Some(root) = target(world).and_then(|entity| crate::prefab_edit::authored_root_of(world, entity))
    else {
        return SELECT_INSTANCE.to_owned();
    };
    let Some(asset) = world
        .get::<regia_scene::prefab::PrefabInstance>(root)
        .map(regia_scene::prefab::PrefabInstance::prefab_guid)
    else {
        return SELECT_INSTANCE.to_owned();
    };
    let Some(project) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
    else {
        return "Open prefab failed: no project is open".to_owned();
    };
    let Some(path) = crate::prefab_variant_edit::find_prefab_by_id(&project, asset) else {
        return format!("Open prefab failed: prefab {asset} has no file in the project");
    };
    match crate::prefab_edit::enter_prefab_edit(world, &path) {
        Ok(()) => format!("Editing {}", path.display()),
        Err(err) => format!("Open prefab failed: {err}"),
    }
}

fn apply_or_revert_all(world: &mut World, apply: bool) -> String {
    let Some(entity) =
        target(world).filter(|entity| crate::prefab_edit::authored_root_of(world, *entity).is_some())
    else {
        return SELECT_INSTANCE.to_owned();
    };
    let list = match crate::prefab_overrides_panel::override_rows(world, entity) {
        Ok(list) => list,
        Err(err) => return format!("{} ({})", err.message, err.code),
    };
    let rows = crate::prefab_overrides_panel::all_rows(world, &list, None);
    if rows.is_empty() {
        return "The selected prefab instance has no overrides".to_owned();
    }
    let result = if apply {
        crate::prefab_overrides_panel::apply_rows(world, &rows)
    } else {
        crate::prefab_overrides_panel::revert_rows(world, &rows)
    };
    let verb = if apply { "Applied" } else { "Reverted" };
    match result {
        Ok(report) => format!("{verb} {}", count(report.done, "override", "overrides")),
        Err(err) => format!(
            "{} all failed: {} ({})",
            if apply { "Apply" } else { "Revert" },
            err.message,
            err.code
        ),
    }
}

fn break_link(world: &mut World) -> String {
    let Some(entity) =
        target(world).filter(|entity| crate::prefab_link::outer_root(world, *entity).is_some())
    else {
        return SELECT_INSTANCE.to_owned();
    };
    match crate::prefab_link::break_prefab_link(world, entity) {
        Ok(report) => format!(
            "Prefab link broken ({} unlinked)",
            count(report.unlinked, "entity", "entities")
        ),
        Err(err) => format!("Break prefab link failed: {} ({})", err.message, err.code),
    }
}

/// The Prefab menu, drawn by the shell's menu bar. Every item is always drawn (greyed out when
/// it cannot run, so `editor.menu_list` and the drawn menu agree). Answers a toast line when an
/// item ran.
pub fn menu(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    let _span = tracing::trace_span!("prefab_menu").entered();
    let mut toast = None;
    for (index, action) in ITEMS.into_iter().enumerate() {
        if index == 2 || index == 4 {
            ui.separator();
        }
        let can_run = enabled(world, action.id);
        let clicked = parity::action_enabled(ui, can_run, action, None)
            .on_hover_ui(|ui| {
                crate::tooltips::RichTooltip::for_action(action, "", None).show(ui);
            })
            .clicked();
        if clicked {
            if let ActionPath::Command(id) = action.path {
                toast = Some(run(world, id));
            }
            ui.close();
        }
    }
    toast
}
