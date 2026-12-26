// SPDX-License-Identifier: MPL-2.0
//! Go to position (ADR-12771, `book/agents/viewport-tools.md`): a small form takes a world
//! position and an optional distance, and the active pane's camera moves there: its target goes
//! to the position, it keeps its direction, and its distance changes only when one is given.
//! The palette command `view.go_to_position` opens the form; `editor.go_to_position` is the
//! agent method. View state: nothing goes on the undo stack.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;
use crate::views::ViewportLayout;

/// The palette command that opens the form.
pub const COMMAND_ID: &str = "view.go_to_position";

/// The smallest distance the form and the method accept.
pub const MIN_DISTANCE: f32 = 0.01;
/// The largest distance the form and the method accept.
pub const MAX_DISTANCE: f32 = 1.0e6;

/// The form's state.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct GoToForm {
    /// The window is shown.
    pub open: bool,
    /// The X, Y, Z and distance fields as typed (an empty distance keeps the pane's).
    pub fields: [String; 4],
    /// The last refusal, shown under the fields.
    pub error: Option<String>,
    /// The X field takes the keyboard on the next frame.
    pub focus_first: bool,
}

/// Why a go-to was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoToError {
    /// A coordinate is missing or not a finite number.
    BadPosition,
    /// The distance is not a number within [`MIN_DISTANCE`]..[`MAX_DISTANCE`].
    BadDistance,
    /// The pane index is not 0-3.
    BadPane,
}

impl GoToError {
    /// The agent error code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::BadPosition => "bad_position",
            Self::BadDistance => "bad_distance",
            Self::BadPane => "bad_pane",
        }
    }

    /// The form's error text.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::BadPosition => tr!(
                "ed-go-to-position-x-y-and-z-must-be-numbers",
                "X, Y and Z must be numbers"
            ),
            Self::BadDistance => tr!(
                "ed-go-to-position-distance-range",
                "The distance must be a number from 0.01 to 1000000, or empty"
            ),
            Self::BadPane => tr!("ed-go-to-position-pane-range", "The pane must be 0 to 3"),
        }
    }
}

/// Parses the form's fields: three coordinates and an optional distance.
///
/// # Errors
///
/// [`GoToError::BadPosition`] or [`GoToError::BadDistance`].
pub fn parse_fields(fields: &[String; 4]) -> Result<(Vec3, Option<f32>), GoToError> {
    let mut xyz = [0.0f32; 3];
    for (slot, text) in xyz.iter_mut().zip(fields.iter()) {
        *slot = text
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or(GoToError::BadPosition)?;
    }
    let distance = match fields[3].trim() {
        "" => None,
        text => Some(check_distance(
            text.parse::<f32>().map_err(|_| GoToError::BadDistance)?,
        )?),
    };
    Ok((Vec3::from_array(xyz), distance))
}

fn check_distance(distance: f32) -> Result<f32, GoToError> {
    if distance.is_finite() && (MIN_DISTANCE..=MAX_DISTANCE).contains(&distance) {
        Ok(distance)
    } else {
        Err(GoToError::BadDistance)
    }
}

/// Moves the camera of pane `pane` (the layout's active pane when `None`) of the main viewport so
/// it looks at `position`, at `distance` when given. Stops that pane's running eased move so it
/// does not overwrite the result. Returns the pane index and its new camera.
///
/// # Errors
///
/// [`GoToError::BadPane`], [`GoToError::BadPosition`] for a non-finite position,
/// [`GoToError::BadDistance`].
pub fn go_to(
    world: &mut World,
    pane: Option<usize>,
    position: Vec3,
    distance: Option<f32>,
) -> Result<(usize, EditorCamera), GoToError> {
    if !position.is_finite() {
        return Err(GoToError::BadPosition);
    }
    let distance = distance.map(check_distance).transpose()?;
    let mut layout = world.get_resource_or_insert_with(ViewportLayout::default).clone();
    let index = pane.unwrap_or(layout.active);
    if index > 3 {
        return Err(GoToError::BadPane);
    }
    let (kind, mut camera) = layout.pane_camera(world, index);
    camera.target = position;
    if let Some(distance) = distance {
        camera.distance = distance;
    }
    layout.set_pane_camera(world, index, camera.clone());
    world.insert_resource(layout);
    let ease_key = if kind == crate::views::ViewKind::Perspective {
        crate::viewport_ops::MAIN_CAMERA
    } else {
        (0, index)
    };
    if let Some(mut eases) = world.get_resource_mut::<crate::viewport_ops::CameraEases>() {
        eases.moves.remove(&ease_key);
    }
    Ok((index, camera))
}

/// Opens the form, filled with the active pane's current target and distance.
pub fn open_form(world: &mut World) {
    let layout = world
        .get_resource::<ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    let (_, camera) = layout.pane_camera(world, layout.active);
    let t = camera.target;
    world.insert_resource(GoToForm {
        open: true,
        fields: [
            format!("{}", t.x),
            format!("{}", t.y),
            format!("{}", t.z),
            String::new(),
        ],
        error: None,
        focus_first: true,
    });
}

/// The status line of the palette command that opens the form.
#[must_use]
pub fn opened_status() -> String {
    tr!("ed-go-to-position-opened", "Go to position…")
}

/// Applies the form's fields; closes it on success, keeps it open with the error otherwise.
pub fn submit(world: &mut World) -> Result<(), GoToError> {
    let mut form = world.get_resource::<GoToForm>().cloned().unwrap_or_default();
    let result =
        parse_fields(&form.fields).and_then(|(position, distance)| go_to(world, None, position, distance));
    match result {
        Ok(_) => {
            form.open = false;
            form.error = None;
            world.insert_resource(form);
            Ok(())
        }
        Err(err) => {
            form.error = Some(err.message());
            world.insert_resource(form);
            Err(err)
        }
    }
}

/// Draws the form while it is open (called every editor frame). Enter goes, Escape closes.
pub fn window(ctx: &egui::Context, world: &mut World) {
    let Some(mut form) = world.get_resource::<GoToForm>().cloned().filter(|f| f.open) else {
        return;
    };
    let mut open = true;
    let mut go = false;
    let mut cancel = false;
    let title = tr!("ed-go-to-position-go-to-position", "Go to position");
    egui::Window::new(&title)
        .id(egui::Id::new("regia-go-to-position"))
        .default_pos(crate::tool_windows::default_pos(ctx, &title))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            let labels = [
                tr!("ed-go-to-position-x", "X"),
                tr!("ed-go-to-position-y", "Y"),
                tr!("ed-go-to-position-z", "Z"),
                tr!("ed-go-to-position-distance", "Distance (optional)"),
            ];
            egui::Grid::new("regia-go-to-position-grid")
                .num_columns(2)
                .show(ui, |ui| {
                    for (slot, (field, label)) in form.fields.iter_mut().zip(labels.iter()).enumerate() {
                        let label = ui.label(label);
                        let edit = ui
                            .add(crate::controls::floor_singleline(ui, field).desired_width(120.0))
                            .labelled_by(label.id);
                        if slot == 0 && form.focus_first {
                            edit.request_focus();
                            form.focus_first = false;
                        }
                        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            go = true;
                        }
                        ui.end_row();
                    }
                });
            if let Some(error) = &form.error {
                ui.colored_label(crate::theme::tokens(world).warn, error);
            }
            ui.horizontal(|ui| {
                if crate::agent_parity::action_button(ui, &crate::agent_parity::GO_TO_POSITION_GO).clicked() {
                    go = true;
                }
                if crate::agent_parity::action_button(ui, &crate::agent_parity::GO_TO_POSITION_CANCEL)
                    .clicked()
                {
                    cancel = true;
                }
            });
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                cancel = true;
            }
        });
    form.open = open && !cancel;
    world.insert_resource(form);
    if go && open && !cancel {
        let _ = submit(world);
    }
}

// ---- Agent method (`book/agents/viewport-tools.md`) ---------------------------------------

fn rpc(err: GoToError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        err.code(),
        err.message(),
        "see book/agents/viewport-tools.md",
    )
}

/// `editor.go_to_position {position, distance?, pane?}`.
fn go_to_position(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let position = params
        .get("position")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 3)
        .and_then(|a| {
            let v: Vec<f32> = a.iter().filter_map(Value::as_f64).map(|x| x as f32).collect();
            <[f32; 3]>::try_from(v).ok()
        })
        .map(Vec3::from_array)
        .ok_or_else(|| rpc(GoToError::BadPosition))?;
    let distance = match params.get("distance") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .map(|d| d as f32)
                .ok_or_else(|| rpc(GoToError::BadDistance))?,
        ),
    };
    let pane = match params.get("pane") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|p| usize::try_from(p).ok())
                .ok_or_else(|| rpc(GoToError::BadPane))?,
        ),
    };
    let (index, camera) = go_to(world, pane, position, distance).map_err(rpc)?;
    let kind = world
        .get_resource::<ViewportLayout>()
        .and_then(|l| l.panes.get(index).map(|p| p.kind))
        .unwrap_or(crate::views::ViewKind::Perspective);
    Ok(json!({
        "pane": index,
        "view": kind.name(),
        "target": camera.target.to_array(),
        "distance": camera.distance,
        "eye": camera.eye().to_array(),
    }))
}

/// The agent methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.go_to_position",
            tool: "regia_go_to_position",
            description: "Move a viewport pane's camera to look at a world position (keeping its direction), optionally at a distance; view state, not undoable",
            params: &[
                ParamSchema {
                    name: "position",
                    kind: "array",
                    required: true,
                    description: "World position [x, y, z]",
                },
                ParamSchema {
                    name: "distance",
                    kind: "number",
                    required: false,
                    description: "Camera distance from the position, 0.01..1000000 (default: keep)",
                },
                ParamSchema {
                    name: "pane",
                    kind: "integer",
                    required: false,
                    description: "Pane index 0-3 (default: the active pane)",
                },
            ],
            result: "{ pane, view, target, distance, eye }",
            mutating: false,
            permission: Permission::Read,
        },
        go_to_position as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(x: &str, y: &str, z: &str, d: &str) -> [String; 4] {
        [x.into(), y.into(), z.into(), d.into()]
    }

    #[test]
    fn the_form_parses_three_coordinates_and_an_optional_distance() {
        assert_eq!(
            parse_fields(&fields("1", " -2.5", "3e1", "")),
            Ok((Vec3::new(1.0, -2.5, 30.0), None))
        );
        assert_eq!(
            parse_fields(&fields("0", "0", "0", "12")),
            Ok((Vec3::ZERO, Some(12.0)))
        );
        assert_eq!(
            parse_fields(&fields("a", "0", "0", "")),
            Err(GoToError::BadPosition)
        );
        assert_eq!(
            parse_fields(&fields("0", "", "0", "")),
            Err(GoToError::BadPosition)
        );
        assert_eq!(
            parse_fields(&fields("0", "0", "inf", "")),
            Err(GoToError::BadPosition)
        );
        assert_eq!(
            parse_fields(&fields("0", "0", "0", "-1")),
            Err(GoToError::BadDistance)
        );
        assert_eq!(
            parse_fields(&fields("0", "0", "0", "x")),
            Err(GoToError::BadDistance)
        );
    }
}
