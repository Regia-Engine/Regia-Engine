// SPDX-License-Identifier: MPL-2.0
//! The Inspector's entity name field (ADR-12781): renames the inspected entity under the Outliner's
//! rules (a blank name is refused, an entity marked unique keeps a unique name), one undo step per
//! rename. F2 while the Inspector has the pointer or the keyboard focus puts the cursor in it with
//! the name selected; Enter or leaving the field commits, Escape restores the name.

use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_scene::prelude::Name;

/// The name field's widget id (per Inspector instance).
pub const NAME_FIELD_ID: &str = "inspector_entity_name";

/// A request to focus the name field on its next draw (the palette's **Rename the inspected
/// entity**).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InspectorRenameFocus;

/// An edit remains attached to the entity on which typing began.
#[derive(Debug, Clone)]
struct Draft {
    entity: Entity,
    text: String,
}

/// A refusal shown under the field: `(reason, message)`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal(&'static str, String);

/// Renames `entity` to `name` with the Outliner's rules. Returns whether the name changed (an
/// unchanged name pushes nothing).
///
/// # Errors
/// `(reason, message)`: `rename_empty` (blank), `unique_name_taken` (the entity is marked unique
/// and another entity has the name), `rename_unnamed` (no level `Name`), `rename_failed`.
pub fn rename_checked(world: &mut World, entity: Entity, name: &str) -> Result<bool, (&'static str, String)> {
    if name.trim().is_empty() {
        return Err(("rename_empty", "the name is blank".to_owned()));
    }
    if world.get::<Name>(entity).is_some_and(|n| n.as_str() == name) {
        return Ok(false);
    }
    if let Some(code) = crate::outliner_columns::rename_refusal(world, entity, name) {
        return Err((
            code,
            format!("this entity is marked unique and another entity is already named {name}"),
        ));
    }
    crate::outliner::rename_entity(world, entity, name)?;
    Ok(true)
}

/// The field's widget id for `entity`: per Inspector instance in the panel, per entity in a pinned
/// window.
#[must_use]
pub fn field_id(world: &World, entity: Entity, window: bool) -> egui::Id {
    if window {
        egui::Id::new((NAME_FIELD_ID, "window", entity.to_bits()))
    } else {
        crate::panel_instances::scoped_id(world, NAME_FIELD_ID)
    }
}

/// The widget that currently has keyboard focus, when egui still has its response.
fn focused_response(ui: &egui::Ui) -> Option<egui::Response> {
    ui.memory(|memory| memory.focused())
        .and_then(|id| ui.ctx().read_response(id))
}

/// Whether this inspector should take F2. Keyboard focus inside its layer and clip wins. Otherwise
/// the pointer over the whole area takes it, unless the keyboard focus is in another layer.
fn claims_rename_keys(ui: &egui::Ui) -> bool {
    let clip = ui.clip_rect();
    let layer = ui.layer_id();
    let focused = focused_response(ui);
    let in_this = focused
        .as_ref()
        .is_some_and(|response| response.layer_id == layer && clip.contains(response.rect.center()));
    if in_this {
        return true;
    }
    let in_other = focused.is_some_and(|response| response.layer_id != layer);
    ui.rect_contains_pointer(ui.max_rect()) && !in_other
}

/// Puts the keyboard focus in field `id` with its whole text (`chars` characters) selected.
fn focus_and_select(ui: &egui::Ui, id: egui::Id, chars: usize) {
    ui.memory_mut(|m| m.request_focus(id));
    let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
    state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
        egui::text::CCursor::new(0),
        egui::text::CCursor::new(chars),
    )));
    state.store(ui.ctx(), id);
}

/// Consumes the temporary draft while holding the UI-data lock.
fn take_draft(ctx: &egui::Context, draft_id: egui::Id) -> Option<Draft> {
    ctx.data_mut(|data| {
        let draft = data.get_temp::<Draft>(draft_id);
        data.remove::<Draft>(draft_id);
        draft
    })
}

/// Finishes one consumed draft without moving its target to the current selection.
fn finish_draft(ctx: &egui::Context, world: &mut World, id: egui::Id, draft: &Draft, escape: bool) {
    let refusal_id = id.with(("refusal", draft.entity.to_bits()));
    if escape {
        ctx.data_mut(|d| d.remove::<Refusal>(refusal_id));
        return;
    }
    match rename_checked(world, draft.entity, &draft.text) {
        Ok(_) => ctx.data_mut(|d| d.remove::<Refusal>(refusal_id)),
        Err((code, message)) => {
            ctx.data_mut(|d| d.insert_temp(refusal_id, Refusal(code, message)));
        }
    }
}

fn finish_pending_at(ui: &egui::Ui, world: &mut World, id: egui::Id, target: Option<Entity>) {
    let draft_id = id.with("draft");
    let Some(draft) = ui
        .data(|d| d.get_temp::<Draft>(draft_id))
        .filter(|draft| Some(draft.entity) != target)
    else {
        return;
    };
    ui.data_mut(|d| d.remove::<Draft>(draft_id));
    finish_draft(
        ui.ctx(),
        world,
        id,
        &draft,
        ui.input(|i| i.key_pressed(egui::Key::Escape)),
    );
    ui.memory_mut(|m| m.surrender_focus(id));
    ui.ctx().request_repaint();
}

/// Finishes the docked Inspector's draft when its target changes or its single-entity field is
/// hidden by an empty or multiple selection (ADR-13347).
pub(super) fn finish_pending(ui: &egui::Ui, world: &mut World, target: Option<Entity>) {
    let id = crate::panel_instances::scoped_id(world, NAME_FIELD_ID);
    finish_pending_at(ui, world, id, target);
}

/// Draws the name row of `entity` (nothing for an entity without a level `Name`). `window` is a
/// pinned Inspector window: it takes F2 only while that window holds the pointer or the keyboard
/// focus. The docked field also takes a pending [`InspectorRenameFocus`], because that request is
/// posted for the panel a command just opened, which may not be under the pointer yet.
pub fn name_field(ui: &mut egui::Ui, world: &mut World, entity: Entity, window: bool) {
    let id = field_id(world, entity, window);
    finish_pending_at(ui, world, id, Some(entity));
    let Some(current) = world.get::<Name>(entity).map(|n| n.as_str().to_owned()) else {
        return;
    };
    crate::agent_parity::action_note(&crate::agent_parity::INSPECTOR_RENAME);
    let draft_id = id.with("draft");
    let refusal_id = id.with(("refusal", entity.to_bits()));
    let claims = claims_rename_keys(ui);
    if !window || claims {
        let requested = world.remove_resource::<InspectorRenameFocus>().is_some();
        let f2 = claims
            && !ui.memory(|m| m.has_focus(id))
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F2));
        if requested || f2 {
            focus_and_select(ui, id, current.chars().count());
        }
    }
    let mut text = ui
        .data(|d| d.get_temp::<Draft>(draft_id))
        .map(|draft| draft.text)
        .unwrap_or_else(|| current.clone());
    let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
    let response = ui
        .horizontal(|ui| {
            ui.label(tr!("ed-inspector-name", "Name"));
            ui.add(
                crate::controls::floor_singleline(ui, &mut text)
                    .id(id)
                    .desired_width(f32::INFINITY),
            )
        })
        .inner;
    let response = crate::a11y_audit::name(
        response,
        egui::WidgetType::TextEdit,
        &tr!("ed-inspector-entity-name", "Entity name"),
    );
    // egui repeats `lost_focus` across passes and two frames. Consuming the draft commits once,
    // so the repeat neither renames again nor clears a refusal it just showed.
    if response.has_focus() {
        ui.data_mut(|d| {
            d.insert_temp(
                draft_id,
                Draft {
                    entity,
                    text: text.clone(),
                },
            );
        });
        if text != current {
            // The field keeps the focus and goes on from the new name.
            let ctx = ui.ctx().clone();
            crate::command::pending_text::note(world, id, move |world| {
                if let Some(draft) = take_draft(&ctx, draft_id) {
                    finish_draft(&ctx, world, id, &draft, false);
                }
            });
        }
    } else if response.lost_focus()
        && let Some(mut draft) = take_draft(ui.ctx(), draft_id)
    {
        draft.text = text;
        finish_draft(ui.ctx(), world, id, &draft, escape);
    }
    if let Some(Refusal(code, message)) = ui.data(|d| d.get_temp::<Refusal>(refusal_id)) {
        let tokens = crate::theme::ui_tokens(ui.ctx());
        let color = crate::theme::diagnostic_color(&tokens, crate::theme::DiagnosticLevel::Warning);
        ui.colored_label(
            color,
            tr!(
                "ed-inspector-rename-refused",
                "Not renamed: { $message }",
                message = message
            ),
        )
        .on_hover_text(tr!(
            "ed-inspector-rename-agent-error-code",
            "Agent: error code { $code }",
            code = code
        ));
    }
}
