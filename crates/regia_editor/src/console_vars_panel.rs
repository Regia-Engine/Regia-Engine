// SPDX-License-Identifier: MPL-2.0
//! The Console Variables panel (ADR-13366): the project's console variable registry
//! ([`crate::console::ConsoleVars`]) as an ordered list. Each row shows the variable's value (an
//! editable field), whether it is parked (its value set aside and the registered default in
//! force, the variable still listed) and where the current value came from (`registered`,
//! `console`, `panel` or `agent`). Up and down buttons move a row; the order is the list order the
//! console's registry keeps. An edit here is what `name value` on the console line does, so the
//! console reads the panel's value back.
//!
//! Console variables are session state, not a document: their edits stay off the undo stack, like
//! a `name value` console line.
//!
//! Agent surface: `editor.console_vars` and `editor.console_var_edit`
//! (`book/agents/editor-console.md`).

use std::collections::BTreeMap;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::agent_parity::{
    CONSOLE_VARS_MOVE_DOWN, CONSOLE_VARS_MOVE_UP, CONSOLE_VARS_PARK, action_bare_checkbox, action_enabled,
};
use crate::console::{ConsoleVars, VarEditError, VarRow, VarSource};
use crate::viewport_agent::Handler;

/// The panel's view state: the value fields being typed in, by variable name. A draft is written
/// to the registry when its field loses focus (Enter or Tab) and dropped on Escape.
#[derive(Resource, Debug, Default)]
pub struct ConsoleVarsPanel {
    drafts: BTreeMap<String, String>,
}

/// The localized name of a value source, for the panel's Source column.
#[must_use]
pub fn source_label(source: VarSource) -> String {
    match source {
        VarSource::Registered => tr!("ed-console-vars-panel-source-registered", "Registered"),
        VarSource::Console => tr!("ed-console-vars-panel-source-console", "Console"),
        VarSource::Panel => tr!("ed-console-vars-panel-source-panel", "Panel"),
        VarSource::Agent => tr!("ed-console-vars-panel-source-agent", "Agent"),
    }
}

/// One registry edit, as the panel and `editor.console_var_edit` ask for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VarEdit {
    /// The new value (unparks a parked variable).
    pub value: Option<String>,
    /// Park (`true`) or unpark (`false`); applied after `value`.
    pub park: Option<bool>,
    /// The new list position (0 = first); applied last.
    pub index: Option<usize>,
}

/// Applies `edit` to `name` in the registry, recording `source` for a new value. The previous
/// value when `edit` set one.
///
/// # Errors
/// [`VarEditError::Unknown`] for an unregistered name (nothing changes),
/// [`VarEditError::IndexOutOfRange`] for a position past the end (checked before anything
/// changes).
pub fn apply_edit(
    world: &mut World,
    name: &str,
    edit: &VarEdit,
    source: VarSource,
) -> Result<Option<String>, VarEditError> {
    let mut vars = world.get_resource_or_insert_with(ConsoleVars::default);
    if vars.get(name).is_none() {
        return Err(VarEditError::Unknown);
    }
    if edit.index.is_some_and(|index| index >= vars.len()) {
        return Err(VarEditError::IndexOutOfRange);
    }
    let previous = match &edit.value {
        Some(value) => vars.set_from(name, value, source),
        None => None,
    };
    if let Some(park) = edit.park {
        vars.set_parked(name, park)?;
    }
    if let Some(index) = edit.index {
        vars.move_to(name, index)?;
    }
    Ok(previous)
}

/// Draws the registry. Only the rows in view are laid out ([`crate::virtual_list::rows`]); every
/// control is a button, checkbox or text field, so Tab reaches each one in row order.
#[tracing::instrument(target = "regia_editor", skip_all, name = "console_vars_panel")]
pub fn console_vars_panel(ui: &mut egui::Ui, world: &mut World) {
    let mut panel = world.remove_resource::<ConsoleVarsPanel>().unwrap_or_default();
    let count = world.get_resource::<ConsoleVars>().map_or(0, ConsoleVars::len);
    if count == 0 {
        ui.label(tr!(
            "ed-console-vars-panel-none",
            "No console variables are registered."
        ));
        ui.weak(tr!(
            "ed-console-vars-panel-none-hint",
            "A project registers them in its editor-side code; the console line reads and sets them by name."
        ));
        world.insert_resource(panel);
        return;
    }
    ui.label(tr!(
        "ed-console-vars-panel-count",
        "{ $count } console variables, in list order. A parked variable keeps its value aside and uses its default.",
        count = count
    ));
    ui.separator();
    let mut edits: Vec<(String, VarEdit)> = Vec::new();
    let height = ui.available_height().max(ui.spacing().interact_size.y);
    crate::virtual_list::rows(ui, "console-vars-rows", count, height, |ui, index| {
        let Some(row) = world
            .get_resource::<ConsoleVars>()
            .and_then(|vars| vars.row(index))
        else {
            return;
        };
        ui.push_id(("console-var", &row.name), |ui| {
            ui.horizontal(|ui| {
                row_ui(ui, &mut panel, &row, index, count, &mut edits);
            });
        });
    });
    // Apply after drawing: one frame's clicks, in the order they were made.
    for (name, edit) in edits {
        if let Err(err) = apply_edit(world, &name, &edit, VarSource::Panel) {
            tracing::debug!(target: "regia_editor", "console variable {name}: {err:?}");
        }
    }
    world.insert_resource(panel);
}

/// One row: position, move buttons, name, value field, park checkbox, value source.
fn row_ui(
    ui: &mut egui::Ui,
    panel: &mut ConsoleVarsPanel,
    row: &VarRow,
    index: usize,
    count: usize,
    edits: &mut Vec<(String, VarEdit)>,
) {
    ui.weak(format!("{}", index + 1));
    let up = action_enabled(ui, index > 0, &CONSOLE_VARS_MOVE_UP, Some("\u{2191}".to_owned()));
    let up = crate::a11y_audit::name(
        up,
        egui::WidgetType::Button,
        &tr!(
            "ed-console-vars-panel-move-up-named",
            "Move { $name } up",
            name = row.name.as_str()
        ),
    );
    if up.clicked() {
        edits.push((
            row.name.clone(),
            VarEdit {
                index: Some(index - 1),
                ..VarEdit::default()
            },
        ));
    }
    let down = action_enabled(
        ui,
        index + 1 < count,
        &CONSOLE_VARS_MOVE_DOWN,
        Some("\u{2193}".to_owned()),
    );
    let down = crate::a11y_audit::name(
        down,
        egui::WidgetType::Button,
        &tr!(
            "ed-console-vars-panel-move-down-named",
            "Move { $name } down",
            name = row.name.as_str()
        ),
    );
    if down.clicked() {
        edits.push((
            row.name.clone(),
            VarEdit {
                index: Some(index + 1),
                ..VarEdit::default()
            },
        ));
    }
    let name = ui.label(row.name.as_str());
    let name = if row.help.is_empty() {
        name
    } else {
        name.on_hover_text(row.help.as_str())
    };
    let parked = row.parked.is_some();
    let mut text = panel
        .drafts
        .get(&row.name)
        .cloned()
        .unwrap_or_else(|| match &row.parked {
            Some(value) => value.clone(),
            None => row.value.clone(),
        });
    let field = ui.add_enabled(
        !parked,
        crate::controls::floor_singleline(ui, &mut text).desired_width(ui.spacing().text_edit_width * 0.6),
    );
    let field = field.labelled_by(name.id);
    if field.changed() {
        panel.drafts.insert(row.name.clone(), text);
    }
    if field.lost_focus()
        && let Some(draft) = panel.drafts.remove(&row.name)
        && !ui.input(|i| i.key_pressed(egui::Key::Escape))
        && draft != row.value
    {
        edits.push((
            row.name.clone(),
            VarEdit {
                value: Some(draft),
                ..VarEdit::default()
            },
        ));
    }
    let mut park = parked;
    let spoken = tr!(
        "ed-console-vars-panel-park-named",
        "Park { $name }",
        name = row.name.as_str()
    );
    if action_bare_checkbox(ui, &CONSOLE_VARS_PARK, &mut park, &spoken).changed() {
        edits.push((
            row.name.clone(),
            VarEdit {
                park: Some(park),
                ..VarEdit::default()
            },
        ));
    }
    if parked {
        ui.weak(tr!(
            "ed-console-vars-panel-parked-default",
            "parked: default { $value } in force",
            value = row.value.as_str()
        ));
    }
    ui.weak(source_label(row.source));
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn bad(code: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn row_json(row: &VarRow, index: usize) -> Value {
    json!({
        "index": index,
        "name": row.name,
        "value": row.value,
        "default": row.default,
        "source": row.source.as_str(),
        "parked": row.parked.is_some(),
        "parked_value": row.parked,
        "help": row.help,
    })
}

/// `editor.console_vars {}`.
fn console_vars(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let rows: Vec<Value> = world.get_resource::<ConsoleVars>().map_or_else(Vec::new, |vars| {
        (0..vars.len())
            .filter_map(|index| vars.row(index).map(|row| row_json(&row, index)))
            .collect()
    });
    Ok(json!({ "count": rows.len(), "vars": rows }))
}

/// `editor.console_var_edit { name, value?, park?, index? }`.
fn console_var_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
        bad(
            "console_var_bad_params",
            "`name` (a string) is required",
            "\"game.speed\"",
        )
    })?;
    let value = match params.get("value") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => {
            return Err(bad(
                "console_var_bad_params",
                "`value` must be a string",
                "\"2.5\"",
            ));
        }
    };
    let park = match params.get("park") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(park)) => Some(*park),
        Some(_) => {
            return Err(bad(
                "console_var_bad_params",
                "`park` must be true or false",
                "true",
            ));
        }
    };
    let index = match params.get("index") {
        None | Some(Value::Null) => None,
        Some(index) => Some(
            index
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .ok_or_else(|| {
                    bad(
                        "console_var_bad_params",
                        "`index` must be a whole number from 0",
                        "0",
                    )
                })?,
        ),
    };
    if value.is_none() && park.is_none() && index.is_none() {
        return Err(bad(
            "console_var_bad_params",
            "give at least one of `value`, `park` or `index`",
            "{\"name\": \"game.speed\", \"value\": \"2.5\"}",
        ));
    }
    let edit = VarEdit { value, park, index };
    let previous = apply_edit(world, name, &edit, VarSource::Agent).map_err(|err| match err {
        VarEditError::Unknown => bad(
            "console_var_unknown",
            format!("{name} is not a registered console variable"),
            "editor.console_vars lists them",
        ),
        VarEditError::IndexOutOfRange => {
            let len = world.get_resource::<ConsoleVars>().map_or(0, ConsoleVars::len);
            bad(
                "console_var_index_out_of_range",
                format!("`index` must be below {len}, the number of console variables"),
                "0 moves the variable to the top",
            )
        }
    })?;
    let vars = world.get_resource_or_insert_with(ConsoleVars::default);
    let position = vars.position(name).unwrap_or_default();
    let mut reply = vars
        .row_named(name)
        .map_or(Value::Null, |row| row_json(&row, position));
    if let (Some(object), Some(previous)) = (reply.as_object_mut(), previous) {
        object.insert("previous".to_owned(), Value::String(previous));
    }
    Ok(reply)
}

/// The panel's agent methods, installed by `agent_ext::all_methods`.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.console_vars",
                tool: "editor_console_vars",
                description: "Lists the project's console variables as the Console Variables panel shows them, in list order: each one's value, registered default, where the value came from (registered, console, panel or agent) and whether it is parked (its value set aside, the default in force).",
                params: &[],
                result: "{ count, vars: [{ index, name, value, default, source (registered | console | panel | agent), parked, parked_value (the set-aside value, or null), help }] }",
                mutating: false,
                permission: Permission::Read,
            },
            console_vars as Handler,
        ),
        (
            MethodSchema {
                name: "editor.console_var_edit",
                tool: "editor_console_var_edit",
                description: "Edits one console variable as the Console Variables panel does: sets its value (which unparks it), parks or unparks it, or moves it to a list position. The console line reads the new value back, with source agent. Console variables are session state: the edit is not on the undo stack.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "The variable name.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "string",
                        required: false,
                        description: "The new value, as typed on the console line.",
                    },
                    ParamSchema {
                        name: "park",
                        kind: "boolean",
                        required: false,
                        description: "true sets the value aside and puts the default in force; false puts the set-aside value back. Applied after value.",
                    },
                    ParamSchema {
                        name: "index",
                        kind: "integer",
                        required: false,
                        description: "The new list position, 0 = first. Applied last.",
                    },
                ],
                result: "{ index, name, value, default, source, parked, parked_value, help, previous? (the value before a value edit) }",
                mutating: true,
                permission: Permission::EditScene,
            },
            console_var_edit as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::UndoStack;

    fn world() -> World {
        let mut world = World::new();
        crate::agent_ext::install(&mut world);
        world.insert_resource(UndoStack::default());
        let mut vars = ConsoleVars::default();
        vars.register("game.speed", "1.0", "time scale");
        vars.register("ai.debug", "0", "draw AI paths");
        vars.register("net.lag_ms", "0", "added latency");
        world.insert_resource(vars);
        world
    }

    fn console_read(world: &mut World, name: &str) -> Value {
        crate::console::submit(world, name)
            .expect("registered console variable")
            .result
            .expect("synchronous console variable reply")
    }

    #[test]
    fn keyboard_parks_and_reorders_variables_at_two_scales() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = world();
            world.resource_mut::<ConsoleVars>().set("game.speed", "2.5");
            let size = [1600.0, 800.0];
            let mut draw = |ui: &mut egui::Ui| {
                egui::CentralPanel::default().show(ui, |ui| console_vars_panel(ui, &mut world));
            };
            frame(&ctx, size, vec![], &mut draw);
            tab_to(&ctx, size, "Park game.speed", false, 24, &mut draw);
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Space, egui::Modifiers::NONE)],
                &mut draw,
            );
            frame(&ctx, size, vec![], &mut draw);
            tab_to(&ctx, size, "Move ai.debug up", false, 24, &mut draw);
            frame(
                &ctx,
                size,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
                &mut draw,
            );
            let vars = world.resource::<ConsoleVars>();
            assert_eq!(
                vars.row(0).expect("valid console variable fixture").name,
                "ai.debug"
            );
            let parked = vars
                .row_named("game.speed")
                .expect("valid console variable fixture");
            assert_eq!(parked.value, "1.0");
            assert_eq!(parked.parked.as_deref(), Some("2.5"));
            assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        }
    }

    #[test]
    fn keyboard_commits_a_value_and_escape_discards_the_next_draft() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        const SIZE: [f32; 2] = [1600.0, 800.0];
        fn draw(ctx: &egui::Context, world: &mut World, events: Vec<egui::Event>) {
            frame(ctx, SIZE, events, |ui| {
                egui::CentralPanel::default().show(ui, |ui| console_vars_panel(ui, world));
            });
        }
        fn enter_draft(ctx: &egui::Context, world: &mut World, value: &str) {
            tab_to(ctx, SIZE, "Park game.speed", false, 24, |ui| {
                egui::CentralPanel::default().show(ui, |ui| console_vars_panel(ui, world));
            });
            draw(ctx, world, vec![key(egui::Key::Tab, egui::Modifiers::SHIFT)]);
            draw(ctx, world, vec![]);
            assert!(ctx.text_edit_focused(), "Shift+Tab reaches the value field");
            draw(
                ctx,
                world,
                vec![
                    key(egui::Key::A, egui::Modifiers::COMMAND),
                    egui::Event::Paste(value.to_owned()),
                ],
            );
            draw(ctx, world, vec![]);
        }
        for scale in [1.0, 1.75] {
            let ctx = egui::Context::default();
            ctx.set_zoom_factor(scale);
            let mut world = world();
            draw(&ctx, &mut world, vec![]);
            enter_draft(&ctx, &mut world, "2.5");
            assert_eq!(console_read(&mut world, "game.speed")["value"], "1.0");
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            );
            draw(&ctx, &mut world, vec![]);
            let committed = console_read(&mut world, "game.speed");
            assert_eq!(committed["value"], "2.5");
            assert_eq!(committed["source"], "panel");
            enter_draft(&ctx, &mut world, "9");
            draw(
                &ctx,
                &mut world,
                vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
            );
            draw(&ctx, &mut world, vec![]);
            assert_eq!(console_read(&mut world, "game.speed")["value"], "2.5");
            draw(&ctx, &mut world, vec![key(egui::Key::Tab, egui::Modifiers::NONE)]);
            draw(&ctx, &mut world, vec![]);
            assert_eq!(console_read(&mut world, "game.speed")["value"], "2.5");
            assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        }
    }

    #[test]
    fn a_panel_edit_is_what_the_console_reads_back() {
        let mut world = world();
        apply_edit(
            &mut world,
            "game.speed",
            &VarEdit {
                value: Some("2.5".into()),
                ..VarEdit::default()
            },
            VarSource::Panel,
        )
        .expect("valid console variable fixture");
        assert_eq!(
            console_read(&mut world, "game.speed"),
            json!({ "var": "game.speed", "value": "2.5", "source": "panel", "parked": false })
        );
        // Parking keeps the variable listed, puts the default in force and the console sees it.
        apply_edit(
            &mut world,
            "game.speed",
            &VarEdit {
                park: Some(true),
                ..VarEdit::default()
            },
            VarSource::Panel,
        )
        .expect("valid console variable fixture");
        assert_eq!(
            console_read(&mut world, "game.speed"),
            json!({ "var": "game.speed", "value": "1.0", "source": "registered", "parked": true })
        );
        let listed = console_vars(&mut world, &json!({})).expect("valid console variable fixture");
        assert_eq!(listed["count"], 3);
        assert_eq!(listed["vars"][0]["parked_value"], "2.5");
        // Unparking puts the panel's value and its source back.
        apply_edit(
            &mut world,
            "game.speed",
            &VarEdit {
                park: Some(false),
                ..VarEdit::default()
            },
            VarSource::Panel,
        )
        .expect("valid console variable fixture");
        assert_eq!(console_read(&mut world, "game.speed")["source"], "panel");
        assert_eq!(console_read(&mut world, "game.speed")["value"], "2.5");
        // A console line set is recorded as the console's.
        crate::console::submit(&mut world, "game.speed 3")
            .expect("valid console variable fixture")
            .result
            .expect("valid console variable fixture");
        let row = &console_vars(&mut world, &json!({})).expect("valid console variable fixture")["vars"][0];
        assert_eq!(
            (row["value"].as_str(), row["source"].as_str()),
            (Some("3"), Some("console"))
        );
        // Session state, not a document: nothing reached the undo stack.
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn the_registry_keeps_a_list_order_the_panel_moves() {
        let mut world = world();
        let names = |world: &mut World| -> Vec<String> {
            console_vars(world, &json!({})).expect("valid console variable fixture")["vars"]
                .as_array()
                .expect("variable rows array")
                .iter()
                .map(|row| row["name"].as_str().expect("variable name").to_owned())
                .collect()
        };
        assert_eq!(names(&mut world), ["game.speed", "ai.debug", "net.lag_ms"]);
        apply_edit(
            &mut world,
            "net.lag_ms",
            &VarEdit {
                index: Some(0),
                ..VarEdit::default()
            },
            VarSource::Panel,
        )
        .expect("valid console variable fixture");
        assert_eq!(names(&mut world), ["net.lag_ms", "game.speed", "ai.debug"]);
        // A refused move changes nothing.
        let refused = apply_edit(
            &mut world,
            "ai.debug",
            &VarEdit {
                value: Some("1".into()),
                index: Some(3),
                ..VarEdit::default()
            },
            VarSource::Panel,
        );
        assert_eq!(refused, Err(VarEditError::IndexOutOfRange));
        assert_eq!(console_read(&mut world, "ai.debug")["value"], "0");
        // Registering a known name again keeps its place.
        world
            .resource_mut::<ConsoleVars>()
            .register("game.speed", "1.5", "time scale");
        assert_eq!(names(&mut world), ["net.lag_ms", "game.speed", "ai.debug"]);
    }

    #[test]
    fn the_edit_method_sets_parks_and_moves_like_the_panel() {
        let mut world = world();
        let reply = console_var_edit(
            &mut world,
            &json!({ "name": "ai.debug", "value": "1", "index": 0 }),
        )
        .expect("valid console variable fixture");
        assert_eq!(reply["previous"], "0");
        assert_eq!(reply["source"], "agent");
        assert_eq!(reply["index"], 0);
        assert_eq!(console_read(&mut world, "ai.debug")["value"], "1");
        let parked = console_var_edit(&mut world, &json!({ "name": "ai.debug", "park": true }))
            .expect("valid console variable fixture");
        assert_eq!(
            (parked["value"].as_str(), parked["parked_value"].as_str()),
            (Some("0"), Some("1"))
        );
        let code = |result: Result<Value, RpcError>| -> String {
            let err = result.expect_err("invalid console variable edit is refused");
            err.data
                .as_ref()
                .and_then(|data| data.get("code"))
                .and_then(Value::as_str)
                .map_or_else(|| format!("{err:?}"), str::to_owned)
        };
        let unknown = console_var_edit(&mut world, &json!({ "name": "no.such", "value": "1" }));
        assert!(code(unknown).contains("console_var_unknown"));
        let out = console_var_edit(&mut world, &json!({ "name": "ai.debug", "index": 9 }));
        assert!(code(out).contains("console_var_index_out_of_range"));
        let empty = console_var_edit(&mut world, &json!({ "name": "ai.debug" }));
        assert!(code(empty).contains("console_var_bad_params"));
    }
}
