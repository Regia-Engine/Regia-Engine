// SPDX-License-Identifier: MPL-2.0
//! Outliner asset drop commits, field selection, and the matching agent method.

use std::path::PathBuf;
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::{EditorCommand as _, SetProperty};
use crate::data_panels::{PanelError, opt_bool, str_param};
use crate::dnd::{
    AssetField, ChildAsset, ContentDrag, DropAction, DropPayload, DropTarget, drop_verdict, kind_of_path,
};
use crate::selection::Selection;
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/outliner.md#editoroutliner_drop_asset";

struct PreparedDrop {
    asset: ContentDrag,
    full: PathBuf,
    action: DropAction,
}

fn prepare(world: &World, entity: Entity, path: &str) -> Result<PreparedDrop, PanelError> {
    let root = crate::mesh_source::project_root(world).ok_or_else(|| {
        PanelError::new(
            "drop_no_project",
            tr!("ed-outliner-drop-no-project", "Open a project to use an asset."),
        )
    })?;
    let full = crate::agent_ext::assets_request_path(&root, "path", path).map_err(|err| {
        PanelError::new(
            "drop_bad_path",
            tr!(
                "ed-outliner-drop-bad-path",
                "Choose a file inside the project's assets directory. { $detail }",
                detail = err.message
            ),
        )
    })?;
    let asset_path = full
        .strip_prefix(&root)
        .map_err(|err| {
            PanelError::new(
                "drop_bad_path",
                tr!(
                    "ed-outliner-drop-path-error",
                    "The asset path is invalid. { $detail }",
                    detail = err.to_string()
                ),
            )
        })?
        .to_string_lossy()
        .replace('\\', "/");
    if !full.is_file() {
        return Err(PanelError::new(
            "drop_asset_not_found",
            tr!(
                "ed-outliner-drop-asset-not-found",
                "The asset { $path } is unavailable.",
                path = &asset_path
            ),
        ));
    }
    let asset = ContentDrag {
        kind: kind_of_path(&asset_path),
        path: asset_path,
    };
    let action = drop_verdict(
        world,
        DropTarget::OutlinerRow {
            entity,
            selection: &Selection::default(),
        },
        DropPayload::Asset(&asset),
    )?;
    Ok(PreparedDrop { asset, full, action })
}

fn assign(world: &mut World, entity: Entity, field: &AssetField, path: String) -> Result<(), PanelError> {
    let mut command = SetProperty::capture(world, entity, field.component, &field.field, Box::new(path))
        .map_err(|err| {
            PanelError::new(
                "drop_assignment_failed",
                tr!(
                    "ed-outliner-drop-assignment-failed",
                    "Could not assign the asset. { $detail }",
                    detail = err.to_string()
                ),
            )
        })?;
    command.apply_or_unwind(world);
    crate::undo_agent::push_discrete(world, Box::new(command));
    Ok(())
}

fn spawn(
    world: &mut World,
    entity: Entity,
    kind: ChildAsset,
    prepared: &PreparedDrop,
) -> Result<Entity, PanelError> {
    crate::content::spawn_child_asset(world, entity, kind, &prepared.asset.path, &prepared.full).map_err(
        |detail| {
            PanelError::new(
                "drop_spawn_failed",
                tr!(
                    "ed-outliner-drop-spawn-failed",
                    "Could not create the child. { $detail }",
                    detail = detail
                ),
            )
        },
    )
}

fn field_refusal() -> PanelError {
    PanelError::new(
        "drop_field_incompatible",
        tr!(
            "ed-outliner-drop-field-incompatible",
            "That component field does not accept this asset on the row."
        ),
    )
}

/// An asset released over a row or chosen through the row's keyboard menu.
pub(super) struct Request {
    pub(super) entity: Entity,
    pub(super) path: String,
    pub(super) anchor: egui::Rect,
}

pub(super) fn selected_asset(world: &World) -> Option<&str> {
    let [path] = world
        .get_resource::<crate::content_actions::ContentSelection>()?
        .paths()
    else {
        return None;
    };
    Some(path)
}

pub(super) fn row_feedback(
    ui: &mut egui::Ui,
    world: &World,
    entity: Option<Entity>,
    rect: egui::Rect,
    selection: &Selection,
    asset: &ContentDrag,
    actions: &mut Vec<super::OutlinerAction>,
) {
    let target = entity.map_or(DropTarget::OutlinerHeading, |entity| DropTarget::OutlinerRow {
        entity,
        selection,
    });
    let verdict = drop_verdict(world, target, DropPayload::Asset(asset));
    let hovered = ui.rect_contains_pointer(rect);
    if let Err(error) = &verdict {
        ui.multiply_opacity(ui.visuals().disabled_alpha());
        if hovered {
            egui::Tooltip::always_open(
                ui.ctx().clone(),
                ui.layer_id(),
                ui.id().with("asset-drop-refusal"),
                egui::PopupAnchor::Pointer,
            )
            .show(|ui| {
                ui.label(&error.message);
            });
        }
    } else if hovered {
        ui.painter().rect_stroke(
            rect,
            ui.visuals().widgets.noninteractive.corner_radius,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
    if hovered
        && ui.input(|i| i.pointer.primary_released())
        && let Some(payload) = egui::DragAndDrop::take_payload::<ContentDrag>(ui.ctx())
    {
        if let Some(entity) = entity {
            actions.push(super::OutlinerAction::DropAsset(Request {
                entity,
                path: payload.path.clone(),
                anchor: rect,
            }));
        } else {
            show_result(ui, world, verdict.map(|_| ()));
        }
    }
}

#[derive(Clone)]
struct FieldMenu {
    entity: Entity,
    path: String,
    fields: Arc<[AssetField]>,
    anchor: egui::PopupAnchor,
    cursor: usize,
    focus: Option<usize>,
}

fn error_id(world: &World) -> egui::Id {
    crate::panel_instances::scoped_id(world, "outliner-asset-drop-error")
}

fn menu_id(world: &World) -> egui::Id {
    crate::panel_instances::scoped_id(world, "outliner-asset-drop-fields")
}

pub(super) fn show_error(ui: &mut egui::Ui, world: &World) {
    if let Some(error) = ui.data(|d| d.get_temp::<PanelError>(error_id(world))) {
        error.draw(ui);
    }
}

fn show_result(ui: &egui::Ui, world: &World, result: Result<(), PanelError>) {
    if let Err(error) = result {
        ui.data_mut(|d| d.insert_temp(error_id(world), error));
    }
}

pub(super) fn begin(ui: &egui::Ui, world: &mut World, request: Request) {
    ui.data_mut(|d| {
        d.remove::<PanelError>(error_id(world));
        d.remove::<FieldMenu>(menu_id(world));
    });
    let Request { entity, path, anchor } = request;
    let result = (|| {
        let prepared = prepare(world, entity, &path)?;
        match prepared.action {
            DropAction::Spawn(kind) => spawn(world, entity, kind, &prepared).map(|_| ()),
            DropAction::Assign(fields) => {
                if let [field] = fields.as_slice() {
                    return assign(world, entity, field, prepared.asset.path);
                }
                let anchor = ui
                    .ctx()
                    .layer_transform_to_global(ui.layer_id())
                    .map_or(anchor, |map| map * anchor);
                ui.data_mut(|d| {
                    d.insert_temp(
                        menu_id(world),
                        FieldMenu {
                            entity,
                            path: prepared.asset.path,
                            fields: fields.into(),
                            anchor: anchor.into(),
                            cursor: 0,
                            focus: Some(0),
                        },
                    )
                });
                Ok(())
            }
            _ => Err(field_refusal()),
        }
    })();
    show_result(ui, world, result);
}

pub(super) fn show_fields(ui: &egui::Ui, world: &mut World) {
    let id = menu_id(world);
    let Some(mut menu) = ui.data(|d| d.get_temp::<FieldMenu>(id)) else {
        return;
    };
    let mut open = true;
    let chosen = egui::Popup::new(id, ui.ctx().clone(), menu.anchor, ui.layer_id())
        .open_bool(&mut open)
        .kind(egui::PopupKind::Menu)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.strong(tr!("ed-outliner-choose-asset-field", "Choose an asset field"));
            let row_height = ui.spacing().interact_size.y;
            let mut scroll = egui::ScrollArea::vertical().max_height(row_height * 8.0);
            let next = ui.input_mut(|input| {
                if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                    Some((menu.cursor + 1).min(menu.fields.len().saturating_sub(1)))
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                    Some(menu.cursor.saturating_sub(1))
                } else {
                    None
                }
            });
            if let Some(index) = next {
                menu.focus = Some(index);
                let row_step = row_height + ui.spacing().item_spacing.y;
                scroll = scroll.vertical_scroll_offset(index.saturating_sub(3) as f32 * row_step);
            }
            let mut chosen = None;
            scroll.show_rows(ui, row_height, menu.fields.len(), |ui, range| {
                for index in range {
                    let field = &menu.fields[index];
                    let component = field.component.rsplit("::").next().unwrap_or(field.component);
                    let label = format!("{component}.{}", field.field);
                    let button = crate::agent_parity::action_button_text(
                        ui,
                        &crate::agent_parity::OUTLINER_USE_SELECTED_ASSET,
                        tr!(
                            "ed-outliner-assign-asset-field",
                            "Assign to { $field }",
                            field = label
                        ),
                    )
                    .on_hover_text(field.component);
                    if menu.focus == Some(index) && !ui.is_sizing_pass() {
                        button.request_focus();
                        menu.focus = None;
                        menu.cursor = index;
                    } else if button.has_focus() {
                        menu.cursor = index;
                    }
                    if button.clicked() {
                        chosen = Some(field.clone());
                        ui.close();
                    }
                }
            });
            chosen
        })
        .and_then(|response| response.inner);
    if let Some(field) = chosen {
        let result = (|| {
            // The entity or its component may have changed while the choice was open.
            let prepared = prepare(world, menu.entity, &menu.path)?;
            let DropAction::Assign(fields) = prepared.action else {
                return Err(field_refusal());
            };
            if !fields.contains(&field) {
                return Err(field_refusal());
            }
            assign(world, menu.entity, &field, prepared.asset.path)
        })();
        show_result(ui, world, result);
    }
    ui.data_mut(|d| {
        if open {
            d.insert_temp(id, menu);
        } else {
            d.remove::<FieldMenu>(id);
        }
    });
}

fn field_json(field: &AssetField) -> Value {
    json!({ "component": field.component, "field": field.field })
}

fn child_kind(kind: ChildAsset) -> &'static str {
    match kind {
        ChildAsset::Prefab => "prefab",
        ChildAsset::Mesh => "mesh",
        ChildAsset::Sound => "sound",
    }
}

fn handle(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let path = str_param(params, "path")?;
    let preview = opt_bool(params, "preview")?.unwrap_or_default();
    let selection = match (params.get("component"), params.get("field")) {
        (None | Some(Value::Null), None | Some(Value::Null)) => None,
        (Some(Value::String(component)), Some(Value::String(field))) => {
            Some((component.as_str(), field.as_str()))
        }
        _ => {
            return Err(RpcError::invalid_params(
                "`component` and `field` must be supplied together as strings",
            ));
        }
    };
    let prepared = prepare(world, entity, path).map_err(|err| err.rpc(HINT))?;
    match &prepared.action {
        DropAction::Spawn(kind) => {
            if selection.is_some() {
                return Err(field_refusal().rpc(HINT));
            }
            let kind_name = child_kind(*kind);
            if preview {
                return Ok(json!({ "status": "spawn", "kind": kind_name }));
            }
            let child = spawn(world, entity, *kind, &prepared).map_err(|err| err.rpc(HINT))?;
            Ok(json!({ "status": "spawned", "kind": kind_name, "entity": child.to_bits() }))
        }
        DropAction::Assign(fields) => {
            let field = match selection {
                Some((component, field)) => Some(
                    fields
                        .iter()
                        .find(|item| item.component == component && item.field == field)
                        .ok_or_else(|| field_refusal().rpc(HINT))?,
                ),
                None => match fields.as_slice() {
                    [field] => Some(field),
                    _ => None,
                },
            };
            if preview || field.is_none() {
                let status = if field.is_some() { "assign" } else { "choose_field" };
                return Ok(
                    json!({ "status": status, "fields": fields.iter().map(field_json).collect::<Vec<_>>() }),
                );
            }
            let Some(field) = field else {
                return Err(field_refusal().rpc(HINT));
            };
            assign(world, entity, field, prepared.asset.path).map_err(|err| err.rpc(HINT))?;
            Ok(json!({ "status": "assigned", "target": field_json(field) }))
        }
        _ => Err(field_refusal().rpc(HINT)),
    }
}

const PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "entity",
        kind: "integer",
        required: true,
        description: "The destination Outliner row.",
    },
    ParamSchema {
        name: "path",
        kind: "string",
        required: true,
        description: "Asset path under the project's assets directory.",
    },
    ParamSchema {
        name: "preview",
        kind: "boolean",
        required: false,
        description: "Return the verdict without making the edit.",
    },
    ParamSchema {
        name: "component",
        kind: "string",
        required: false,
        description: "The full component path returned in the field choices.",
    },
    ParamSchema {
        name: "field",
        kind: "string",
        required: false,
        description: "The dotted field path returned in the field choices.",
    },
];

pub(super) fn method() -> (MethodSchema, Handler) {
    (
        MethodSchema {
            name: "editor.outliner_drop_asset",
            tool: "outliner_drop_asset",
            description: "Drop a Content Browser asset on an Outliner entity row as one undo step. Previews and ambiguous fields report the available choices without editing.",
            params: PARAMS,
            result: "{ status, kind?, entity?, fields?: [{ component, field }], target?: { component, field } }",
            mutating: true,
            permission: Permission::EditScene,
        },
        handle as Handler,
    )
}
