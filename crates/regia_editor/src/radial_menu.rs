// SPDX-License-Identifier: MPL-2.0
//! Transient editor context wheel using the game UI radial state machine (spec 19 § 10.23).
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_ui::radial::{RadialEventKind, RadialInput, RadialMenu, RadialSector};
use serde_json::{Value, json};

const ENTRIES: &[(&str, &str)] = &[
    ("Undo", "Edit/Undo"),
    ("Redo", "Edit/Redo"),
    ("Duplicate", "Edit/Duplicate"),
    ("Delete", "Edit/Delete"),
    ("Copy", "Edit/Copy"),
    ("Frame selection", "View/Frame selection"),
];

fn label(index: usize) -> String {
    match index {
        0 => tr!("ed-radial-menu-undo", "Undo"),
        1 => tr!("ed-radial-menu-redo", "Redo"),
        2 => tr!("ed-radial-menu-duplicate", "Duplicate"),
        3 => tr!("ed-radial-menu-delete", "Delete"),
        4 => tr!("ed-radial-menu-copy", "Copy"),
        _ => tr!("ed-radial-menu-frame", "Frame selection"),
    }
}

#[derive(Resource)]
struct Wheel {
    menu: RadialMenu,
    origin: Option<egui::Pos2>,
}
impl Default for Wheel {
    fn default() -> Self {
        let mut menu = RadialMenu::new(
            ENTRIES
                .iter()
                .map(|(label, path)| RadialSector::new(*path, *label))
                .collect(),
        );
        menu.animation_secs = 0.0;
        Self { menu, origin: None }
    }
}
fn fail(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!("see book/agents/editor-nice-parity.md"));
    }
    error
}

fn refresh(world: &World, wheel: &mut Wheel) {
    use crate::agent_parity::{
        EDIT_COPY, EDIT_DELETE, EDIT_DUPLICATE, EDIT_REDO, EDIT_UNDO, VIEW_FRAME_SELECTION,
    };
    let actions = [
        &EDIT_UNDO,
        &EDIT_REDO,
        &EDIT_DUPLICATE,
        &EDIT_DELETE,
        &EDIT_COPY,
        &VIEW_FRAME_SELECTION,
    ];
    for (sector, action) in wheel.menu.sectors.iter_mut().zip(actions) {
        sector.enabled = if action.id == VIEW_FRAME_SELECTION.id {
            world
                .get_resource::<crate::selection::Selection>()
                .is_some_and(|s| !s.is_empty())
        } else {
            crate::menus::action_enabled(world, action)
        };
    }
}

fn state(wheel: &Wheel) -> Value {
    json!({"open":wheel.menu.open,"selected":wheel.menu.selection.sector(),
        "entries":wheel.menu.sectors.iter().map(|s| json!({"label":s.label,"path":s.id,"enabled":s.enabled})).collect::<Vec<_>>()})
}
fn advance(world: &mut World, wheel: &mut Wheel, input: RadialInput) -> Result<Value, RpcError> {
    refresh(world, wheel);
    let mut events = Vec::new();
    wheel.menu.step(&input, 0.0, &mut events);
    let mut result = None;
    for event in events {
        if let RadialEventKind::Select { id, .. } = event {
            if id == "View/Frame selection" {
                crate::command_palette::frame_selection(world);
                result = Some(json!({"framed":true}));
            } else {
                result = Some(
                    crate::viewport_ops::invoke_menu(world, &id)
                        .map_err(|e| fail("radial_menu_command_failed", e.to_string()))?,
                );
            }
        }
    }
    let mut out = state(wheel);
    if let Some(result) = result {
        out["result"] = result;
    }
    Ok(out)
}
fn handle(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut wheel = world.remove_resource::<Wheel>().unwrap_or_default();
    let result = (|| {
        let mut input = RadialInput::default();
        let op = match params.get("op") {
            None => "state",
            Some(value) => value
                .as_str()
                .ok_or_else(|| fail("radial_menu_invalid", "op must be a string"))?,
        };
        match op {
            "state" => {}
            "open" => {
                wheel.menu.open();
                wheel.origin = None;
            }
            "cancel" => input.cancel = true,
            "confirm" => input.confirm = true,
            "step" => {
                input.step = params
                    .get("delta")
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
                    .filter(|n| (-12..=12).contains(n))
                    .ok_or_else(|| fail("radial_menu_invalid", "delta must be an integer in -12..=12"))?
            }
            "point" => {
                let x = params.get("x").and_then(Value::as_f64);
                let y = params.get("y").and_then(Value::as_f64);
                match (x, y) {
                    (Some(x), Some(y))
                        if x.is_finite() && y.is_finite() && x.abs() <= 1.0 && y.abs() <= 1.0 =>
                    {
                        input.vector = Some([x as f32, y as f32]);
                        input.dead_zone = 0.35;
                    }
                    _ => {
                        return Err(fail(
                            "radial_menu_invalid",
                            "x and y must be finite numbers in -1..=1",
                        ));
                    }
                }
            }
            _ => {
                return Err(fail(
                    "radial_menu_invalid",
                    "op must be state, open, step, point, confirm or cancel",
                ));
            }
        }
        advance(world, &mut wheel, input)
    })();
    world.insert_resource(wheel);
    result
}

/// Draws the wheel and handles Shift+F10, arrows, Enter, Escape and pointer input.
pub fn frame(ctx: &egui::Context, world: &mut World) {
    let _span = tracing::info_span!("editor.radial_menu").entered();
    let open =
        !ctx.text_edit_focused() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::SHIFT, egui::Key::F10));
    if open {
        let _ = handle(world, &json!({"op":"open"}));
    }
    if !world.get_resource::<Wheel>().is_some_and(|w| w.menu.open) {
        return;
    }
    let mut wheel = world.remove_resource::<Wheel>().unwrap_or_default();
    let scale = ctx.global_style().spacing.interact_size.y / 18.0;
    let radius = 100.0 * scale;
    let margin = egui::vec2(radius + 65.0 * scale, radius + 24.0 * scale);
    let bounds = ctx.content_rect();
    let origin = *wheel.origin.get_or_insert_with(|| {
        let p = ctx.pointer_hover_pos().unwrap_or(bounds.center());
        egui::pos2(
            p.x.clamp(
                bounds.left() + margin.x,
                (bounds.right() - margin.x).max(bounds.left() + margin.x),
            ),
            p.y.clamp(
                bounds.top() + margin.y,
                (bounds.bottom() - margin.y).max(bounds.top() + margin.y),
            ),
        )
    });
    let mut input = RadialInput::default();
    ctx.input_mut(|i| {
        input.cancel = i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        input.confirm = i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
        if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown)
        {
            input.step = 1;
        }
        if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
            || i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp)
        {
            input.step = -1;
        }
        if i.pointer.primary_clicked()
            && let Some(p) = i.pointer.hover_pos()
        {
            if p.distance(origin) <= radius + 65.0 * scale {
                input.vector = Some([(p.x - origin.x) / radius, (origin.y - p.y) / radius]);
                input.dead_zone = 0.35;
                input.confirm = true;
            } else {
                input.cancel = true;
            }
        }
        if i.pointer.delta() != egui::Vec2::ZERO
            && let Some(p) = i.pointer.hover_pos()
        {
            input.vector = Some([(p.x - origin.x) / radius, (origin.y - p.y) / radius]);
            input.dead_zone = 0.35;
        }
    });
    refresh(world, &mut wheel);
    let selected = wheel.menu.selection.sector();
    // Catch pointer clicks across the frame before painting the wheel so a click inside the disc
    // or outside it to cancel never leaks through to the viewport pick underneath.
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::new("editor-radial-menu-backdrop"))
        .order(egui::Order::Foreground)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            let _ = ui.allocate_rect(screen, egui::Sense::click());
        });
    egui::Area::new(egui::Id::new("editor-radial-menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(origin - margin)
        .show(ctx, |ui| {
            ui.set_min_size(margin * 2.0);
            let center = ui.min_rect().min + margin;
            let visuals = ui.visuals();
            ui.painter()
                .circle_filled(center, radius + 24.0 * scale, visuals.window_fill);
            for (i, sector) in wheel.menu.sectors.iter().enumerate() {
                let angle = wheel.menu.geometry(0.35).centre_angle(i);
                let p = center + egui::vec2(angle.sin(), -angle.cos()) * radius;
                let rect = egui::Rect::from_center_size(p, egui::vec2(124.0, 30.0) * scale);
                let response = ui
                    .add_enabled_ui(sector.enabled, |ui| {
                        ui.put(
                            rect,
                            egui::Button::new(label(i)).selected(selected == Some(i)).sense(
                                if sector.enabled {
                                    egui::Sense::click()
                                } else {
                                    egui::Sense::hover()
                                },
                            ),
                        )
                    })
                    .inner;
                if response.clicked() {
                    input.vector = Some([angle.sin(), angle.cos()]);
                    input.confirm = true;
                }
            }
        });
    if let Err(e) = advance(world, &mut wheel, input) {
        tracing::warn!("radial menu: {}", e.message);
    }
    world.insert_resource(wheel);
}

/// Agent surface for the same wheel used by the shell.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.radial_menu",
            tool: "radial_menu",
            description: "Editor radial context menu: state, open, step, point, confirm or cancel. Arrows skip disabled actions; Enter invokes the selected existing editor command.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "state (default), open, step, point, confirm, cancel",
                },
                ParamSchema {
                    name: "delta",
                    kind: "number",
                    required: false,
                    description: "step: -12..=12 sectors",
                },
                ParamSchema {
                    name: "x",
                    kind: "number",
                    required: false,
                    description: "point: normalized horizontal vector -1..=1",
                },
                ParamSchema {
                    name: "y",
                    kind: "number",
                    required: false,
                    description: "point: normalized upward vector -1..=1",
                },
            ],
            result: "{open,selected,entries:[{label,path,enabled}],result?}",
            mutating: true,
            permission: Permission::EditScene,
        },
        handle,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_closed_wheel_is_not_initialized_by_idle_frames() {
        let mut world = World::new();
        let ctx = egui::Context::default();
        for _ in 0..100 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| frame(ui.ctx(), &mut world));
            output.textures_delta.clear();
            assert!(!world.contains_resource::<Wheel>());
        }
    }
}
