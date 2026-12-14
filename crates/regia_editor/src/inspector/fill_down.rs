// SPDX-License-Identifier: MPL-2.0
//! Numeric field fill-down: validate the complete range, then commit one undo group.
use super::reflect_ui::Change;
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::attrs::EditorAttrs;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, ReflectMut, ReflectRef};
use serde_json::{Value, json};

fn fail(message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), json!("fill_down_invalid"));
        data.insert("hint".into(), json!("see book/agents/editor-nice-parity.md"));
    }
    error
}
fn numeric(value: &dyn PartialReflect) -> Option<f64> {
    macro_rules! number { ($($ty:ty),*) => { $(if let Some(v) = value.try_downcast_ref::<$ty>() { return Some(*v as f64); })* }; }
    number!(
        f32, f64, i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
    );
    None
}
fn fields(world: &World, entity: Entity, component: &str) -> Vec<String> {
    let Some(registry) = world.get_resource::<AppTypeRegistry>() else {
        return Vec::new();
    };
    let registry = registry.read();
    let Some(registration) = registry
        .get_with_type_path(component)
        .or_else(|| registry.get_with_short_type_path(component))
        .or_else(|| regia_core::brand::lookup_type_path(component, |path| registry.get_with_type_path(path)))
    else {
        return Vec::new();
    };
    let Some(reflection) = registration.data::<ReflectComponent>() else {
        return Vec::new();
    };
    let Ok(entity) = world.get_entity(entity) else {
        return Vec::new();
    };
    let Some(value) = reflection.reflect(entity) else {
        return Vec::new();
    };

    let ReflectRef::Struct(s) = value.reflect_ref() else {
        return Vec::new();
    };
    (0..s.field_len())
        .filter_map(|i| {
            let field = s.field_at(i)?;
            let info = s.get_represented_struct_info()?.field_at(i)?;
            let attrs = EditorAttrs::from_custom(info.custom_attributes());
            if attrs.hidden
                || (attrs.edit_condition_hides
                    && attrs.edit_condition.is_some_and(|condition| {
                        super::condition::evaluate(condition, value.as_partial_reflect()) != Some(true)
                    }))
            {
                return None;
            }
            numeric(field)?;
            Some(s.name_at(i)?.to_string())
        })
        .collect()
}

/// Copies a numeric source to compatible top-level fields, atomically and as one undo step.
///
/// # Errors
/// Refuses missing, nonnumeric, differently typed, hidden, read-only, condition-disabled or
/// out-of-range fields before changing the component.
pub fn apply(
    world: &mut World,
    entity: Entity,
    component: &str,
    source: &str,
    targets: &[String],
) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("inspector.fill_down").entered();
    if targets.is_empty() || targets.len() > 128 {
        return Err(fail("targets must contain 1..=128 field names"));
    }
    let mut edited =
        crate::command::read_property(world, entity, component, "").map_err(|e| fail(e.to_string()))?;
    let ReflectRef::Struct(s) = edited.reflect_ref() else {
        return Err(fail("fill-down requires a struct component"));
    };
    let source_value = s
        .field(source)
        .and_then(super::reflect_ui::clone_value)
        .ok_or_else(|| fail("source must be a top-level field"))?;
    let number = numeric(source_value.as_ref())
        .filter(|v| v.is_finite())
        .ok_or_else(|| fail("source must be a finite number"))?;
    let info = s
        .get_represented_struct_info()
        .ok_or_else(|| fail("component has no struct metadata"))?;
    let source_info = info.field(source).ok_or_else(|| fail("unknown source"))?;
    let source_attrs = EditorAttrs::from_custom(source_info.custom_attributes());
    if source_attrs.hidden
        || source_attrs.read_only
        || source_attrs
            .edit_condition
            .is_some_and(|condition| super::condition::evaluate(condition, edited.as_ref()) != Some(true))
    {
        return Err(fail("source is hidden, read-only or disabled"));
    }
    let mut seen = std::collections::BTreeSet::new();
    for target in targets {
        if target == source || !seen.insert(target) {
            return Err(fail("targets must be distinct and exclude source"));
        }
        let field = s
            .field(target)
            .ok_or_else(|| fail(format!("unknown field {target}")))?;
        if numeric(field).is_none() || field.reflect_type_path() != source_value.reflect_type_path() {
            return Err(fail(format!("{target} must have the source's numeric type")));
        }
        let attrs = EditorAttrs::from_custom(
            info.field(target)
                .ok_or_else(|| fail("unknown field"))?
                .custom_attributes(),
        );
        if attrs.hidden
            || attrs.read_only
            || attrs.range.as_ref().is_some_and(|range| !range.contains(&number))
            || attrs
                .edit_condition
                .is_some_and(|condition| super::condition::evaluate(condition, edited.as_ref()) != Some(true))
        {
            return Err(fail(format!(
                "{target} is protected, disabled or outside its range"
            )));
        }
    }
    let ReflectMut::Struct(s) = edited.reflect_mut() else {
        return Err(fail("component is not mutable"));
    };
    for target in targets {
        s.field_mut(target)
            .ok_or_else(|| fail("field disappeared"))?
            .try_apply(source_value.as_ref())
            .map_err(|e| fail(e.to_string()))?;
    }
    let changes: Vec<_> = targets
        .iter()
        .map(|path| Change {
            path: path.clone(),
            discrete: true,
        })
        .collect();
    let report = super::multi::commit_widget_changes(world, &[entity], component, edited.as_ref(), &changes)
        .map_err(|e| fail(e.to_string()))?;
    Ok(json!({"filled":targets,"undo_depth":report.undo_depth}))
}

pub(super) fn apply_range(
    world: &mut World,
    entity: Entity,
    component: &str,
    source: &str,
    through: &str,
) -> Result<Value, RpcError> {
    let names = fields(world, entity, component);
    let from = names
        .iter()
        .position(|n| n == source)
        .ok_or_else(|| fail("source must be numeric"))?;
    let to = names
        .iter()
        .position(|n| n == through)
        .filter(|to| *to > from)
        .ok_or_else(|| fail("drop on a later numeric field"))?;
    let source_value =
        crate::command::read_property(world, entity, component, source).map_err(|e| fail(e.to_string()))?;
    let targets: Vec<String> = names[from + 1..=to]
        .iter()
        .filter(|name| {
            crate::command::read_property(world, entity, component, name)
                .ok()
                .is_some_and(|target| target.reflect_type_path() == source_value.reflect_type_path())
        })
        .cloned()
        .collect();
    apply(world, entity, component, source, &targets)
}

/// Draws keyboard fill-down controls and drag handles for a component's numeric fields.
pub fn controls(ui: &mut egui::Ui, world: &mut World, entity: Entity, component: &str) {
    ui.push_id(("field-fill-down", entity.to_bits(), component), |ui| {
        egui::CollapsingHeader::new(tr!("ed-inspector-fill-down-title", "Fill down numeric fields"))
            .id_salt("fill-down-controls")
            .show(ui, |ui| {
                let _ = range_ui(ui, world, entity, component);
            });
    });
}
fn range_ui(ui: &mut egui::Ui, world: &mut World, entity: Entity, component: &str) -> Option<egui::Response> {
    let _span = tracing::trace_span!("inspector.fill_down_controls").entered();
    let names = fields(world, entity, component);
    if names.len() < 2 {
        ui.weak(tr!(
            "ed-inspector-fill-down-needs-fields",
            "This component needs at least two numeric fields."
        ));
        return None;
    }

    let key = ui.id().with("range");
    let (mut source, mut end) = ui
        .data_mut(|d| d.get_temp::<(String, String)>(key))
        .unwrap_or_else(|| (names[0].clone(), names[1].clone()));
    ui.label(tr!(
        "ed-inspector-fill-down-help",
        "Shift-drag a numeric label down, drag a handle, or choose a range and Apply."
    ));
    egui::ComboBox::from_id_salt("source")
        .selected_text(tr!(
            "ed-inspector-fill-down-from",
            "From: { $field }",
            field = source
        ))
        .show_ui(ui, |ui| {
            for name in &names {
                ui.selectable_value(&mut source, name.clone(), name);
            }
        });
    egui::ComboBox::from_id_salt("end")
        .selected_text(tr!(
            "ed-inspector-fill-down-through",
            "Through: { $field }",
            field = end
        ))
        .show_ui(ui, |ui| {
            for name in &names {
                ui.selectable_value(&mut end, name.clone(), name);
            }
        });
    let valid = names
        .iter()
        .position(|name| name == &source)
        .zip(names.iter().position(|name| name == &end))
        .is_some_and(|(from, through)| through > from);
    let apply = ui
        .add_enabled(
            valid,
            egui::Button::new(tr!("ed-inspector-fill-down-apply", "Apply fill down")),
        )
        .on_disabled_hover_text(tr!(
            "ed-inspector-fill-down-unavailable",
            "Choose a visible source and a later visible target."
        ));
    let mut pick = apply.clicked().then(|| (source.clone(), end.clone()));
    for name in &names {
        let r = ui.add(
            egui::Button::new(tr!(
                "ed-inspector-fill-down-handle",
                "Fill handle: { $field }",
                field = name
            ))
            .sense(egui::Sense::click_and_drag()),
        );
        r.dnd_set_drag_payload((entity.to_bits(), component.to_string(), name.clone()));
        if let Some(payload) = r.dnd_release_payload::<(u64, String, String)>()
            && payload.0 == entity.to_bits()
            && payload.1 == component
        {
            pick = Some((payload.2.clone(), name.clone()));
        }
    }
    ui.data_mut(|d| d.insert_temp(key, (source, end)));
    if let Some((from, to)) = pick
        && !ui.ctx().will_discard()
    {
        let result = apply_range(world, entity, component, &from, &to);
        let message = match result {
            Ok(_) => tr!("ed-inspector-fill-down-done", "Fields filled"),
            Err(e) => e.message,
        };
        ui.data_mut(|d| d.insert_temp(key.with("notice"), message));
    }
    if let Some(notice) = ui.data_mut(|d| d.get_temp::<String>(key.with("notice"))) {
        ui.label(notice);
    }
    Some(apply)
}

fn handle(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = params
        .get("entity")
        .and_then(Value::as_u64)
        .and_then(crate::command::entity_from_bits)
        .ok_or_else(|| fail("entity must be valid entity bits"))?;
    let component = params
        .get("component")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("component required"))?;
    let source = params
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("source required"))?;
    let targets = params
        .get("targets")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("targets array required"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| fail("targets must be strings"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    apply(world, entity, component, source, &targets)
}
/// Inspector fill-down protocol surface.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.field_fill_down",
            tool: "field_fill_down",
            description: "Copy a numeric source to compatible top-level fields of a component as one atomic undo step. Refuses protected, disabled, out-of-range or incompatible targets.",
            params: &[
                ParamSchema {
                    name: "entity",
                    kind: "number",
                    required: true,
                    description: "Entity bits",
                },
                ParamSchema {
                    name: "component",
                    kind: "string",
                    required: true,
                    description: "Component name or type path",
                },
                ParamSchema {
                    name: "source",
                    kind: "string",
                    required: true,
                    description: "Top-level numeric field",
                },
                ParamSchema {
                    name: "targets",
                    kind: "array",
                    required: true,
                    description: "1..=128 distinct top-level fields with the same numeric type",
                },
            ],
            result: "{filled,undo_depth}",
            mutating: true,
            permission: Permission::EditScene,
        },
        handle,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::prelude::*;
    thread_local! { static CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

    #[derive(Component, Reflect, Default)]
    #[reflect(Component, Default, Clone)]
    struct Counted {
        first: f32,
        second: f32,
        payload: Vec<u8>,
    }
    impl Clone for Counted {
        fn clone(&self) -> Self {
            CLONES.with(|n| n.set(n.get() + 1));
            Self {
                first: self.first,
                second: self.second,
                payload: self.payload.clone(),
            }
        }
    }
    #[test]
    fn idle_fill_controls_do_not_clone_the_inspected_component() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.register_type::<Counted>();
        let e = app
            .world_mut()
            .spawn(Counted {
                first: 1.0,
                second: 2.0,
                payload: vec![0; 65536],
            })
            .id();
        CLONES.with(|n| n.set(0));
        let _ = crate::command::read_property(app.world(), e, "Counted", "").expect("control clone");
        assert_eq!(
            CLONES.with(std::cell::Cell::get),
            1,
            "counter detects a reflected clone"
        );
        CLONES.with(|n| n.set(0));
        let ctx = egui::Context::default();
        for _ in 0..100 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = range_ui(ui, app.world_mut(), e, "Counted");
            });
            output.textures_delta.clear();
        }
        assert_eq!(
            CLONES.with(std::cell::Cell::get),
            0,
            "idle range controls borrow fields"
        );
    }
    #[derive(Component, Reflect, Clone, Default)]
    #[reflect(Component, Default)]
    struct Conditional {
        source: f32,
        #[reflect(@regia_ecs::attrs::EditCondition("enabled"), @regia_ecs::attrs::EditConditionHides)]
        first: f32,
        second: f32,
        enabled: bool,
    }
    #[test]
    fn hiding_a_selected_target_does_not_retarget_the_fill() {
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.register_type::<Conditional>();
        app.init_resource::<crate::command::UndoStack>();
        let e = app
            .world_mut()
            .spawn(Conditional {
                source: 7.0,
                first: 2.0,
                second: 3.0,
                enabled: true,
            })
            .id();
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            range_ui(ui, app.world_mut(), e, "Conditional")
                .expect("range")
                .request_focus();
        });
        output.textures_delta.clear();
        app.world_mut()
            .get_mut::<Conditional>(e)
            .expect("component")
            .enabled = false;
        let mut output = ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                assert!(
                    !range_ui(ui, app.world_mut(), e, "Conditional")
                        .expect("range")
                        .enabled()
                );
            },
        );
        output.textures_delta.clear();
        assert_eq!(app.world().get::<Conditional>(e).expect("component").second, 3.0);
        assert_eq!(
            app.world().resource::<crate::command::UndoStack>().undo_depth(),
            0
        );
    }
}
