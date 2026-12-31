// SPDX-License-Identifier: MPL-2.0
//! Numeric field fill-down: drag-down (or drag-up) across stacked scalar numeric fields
//! (top-level or nested structs, single or multi-entity selection), validate the complete range,
//! then commit one atomic prefab-aware undo step.

use std::collections::BTreeSet;

use super::reflect_ui::Change;
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::attrs::EditorAttrs;
use regia_ecs::prelude::*;
use regia_ecs::reflect::{AppTypeRegistry, PartialReflect, ReflectComponent, ReflectMut, ReflectRef};
use serde_json::{Value, json};

const MAX_TARGETS: usize = 128;
const MAX_ENTITIES: usize = 128;

fn fail(message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), json!("fill_down_invalid"));
        data.insert("hint".into(), json!("see book/agents/editor-nice-parity.md"));
    }
    error
}

/// Converts a reflected scalar numeric value to `f64` for finiteness and `@Range` checks.
fn numeric(value: &dyn PartialReflect) -> Option<f64> {
    macro_rules! number {
        ($($ty:ty),*) => {
            $(if let Some(v) = value.try_downcast_ref::<$ty>() { return Some(*v as f64); })*
        };
    }
    number!(
        f32, f64, i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
    );
    None
}

/// Whether `value` is a scalar numeric leaf (`f32`, `f64`, or signed/unsigned integer).
#[must_use]
pub(crate) fn is_scalar_numeric(value: &dyn PartialReflect) -> bool {
    numeric(value).is_some()
}

/// Struct types that draw inline (vectors, quaternions, colors, bit-layers) rather than as
/// stacked scalar rows in the Inspector.
fn is_inline_leaf_struct(type_path: &str) -> bool {
    type_path.starts_with("glam::")
        || type_path.ends_with("::Color")
        || type_path.ends_with("::LinearRgba")
        || type_path.ends_with("::Srgba")
        || type_path.ends_with("::Hsla")
        || type_path.ends_with("::Oklaba")
        || type_path.ends_with("::Layers")
        || type_path.contains("Range<")
        || type_path.contains("RangeInclusive<")
}

fn collect_fields(value: &dyn PartialReflect, prefix: &str, out: &mut Vec<String>) {
    let ReflectRef::Struct(s) = value.reflect_ref() else {
        return;
    };
    if is_inline_leaf_struct(value.reflect_type_path()) {
        return;
    }
    let Some(info) = s.get_represented_struct_info() else {
        return;
    };
    for i in 0..s.field_len() {
        let Some(field) = s.field_at(i) else {
            continue;
        };
        let Some(field_info) = info.field_at(i) else {
            continue;
        };
        let attrs = EditorAttrs::from_custom(field_info.custom_attributes());
        if attrs.hidden
            || (attrs.edit_condition_hides
                && attrs
                    .edit_condition
                    .is_some_and(|condition| super::condition::evaluate(condition, value) != Some(true)))
        {
            continue;
        }
        let Some(name) = s.name_at(i) else {
            continue;
        };
        let full = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        if numeric(field).is_some() {
            out.push(full);
        } else if matches!(field.reflect_ref(), ReflectRef::Struct(_)) {
            collect_fields(field, &full, out);
        }
    }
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
    let Ok(entity_ref) = world.get_entity(entity) else {
        return Vec::new();
    };
    let Some(value) = reflection.reflect(entity_ref) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_fields(value.as_partial_reflect(), "", &mut out);
    out
}

/// Walks a dotted struct path (`"intensity"` or `"filter.cutoff"`) and returns the field reference,
/// its leaf attributes, and whether any ancestor or the leaf itself is hidden, read-only or
/// disabled by `@EditCondition`.
fn resolve_field<'a>(
    root: &'a dyn PartialReflect,
    path: &str,
) -> Result<(&'a dyn PartialReflect, EditorAttrs, bool), RpcError> {
    if path.is_empty() {
        return Err(fail("field path must be non-empty"));
    }
    let mut current = root;
    let mut blocked = false;
    let mut leaf_attrs = EditorAttrs::default();
    for segment in path.split('.') {
        let ReflectRef::Struct(s) = current.reflect_ref() else {
            return Err(fail(format!("unknown field {path}")));
        };
        let info = s
            .get_represented_struct_info()
            .ok_or_else(|| fail("component has no struct metadata"))?;
        let field_info = info
            .field(segment)
            .ok_or_else(|| fail(format!("unknown field {path}")))?;
        let attrs = EditorAttrs::from_custom(field_info.custom_attributes());
        if attrs.hidden
            || attrs.read_only
            || attrs
                .edit_condition
                .is_some_and(|condition| super::condition::evaluate(condition, current) != Some(true))
        {
            blocked = true;
        }
        current = s
            .field(segment)
            .ok_or_else(|| fail(format!("unknown field {path}")))?;
        leaf_attrs = attrs;
    }
    Ok((current, leaf_attrs, blocked))
}

fn resolve_field_mut<'a>(root: &'a mut dyn PartialReflect, path: &str) -> Option<&'a mut dyn PartialReflect> {
    let mut current = root;
    for segment in path.split('.') {
        let ReflectMut::Struct(s) = current.reflect_mut() else {
            return None;
        };
        current = s.field_mut(segment)?;
    }
    Some(current)
}

/// Copies a numeric source to compatible fields of one entity, atomically and as one undo step.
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
    apply_multi(world, &[entity], component, source, targets)
}

/// Copies a numeric source field from the first entity to compatible fields across all `entities`,
/// atomically and as one global prefab-aware undo step.
///
/// # Errors
/// Refuses empty/oversized entity or target lists, duplicate targets, non-finite sources, or any
/// missing, nonnumeric, differently typed, hidden, read-only, condition-disabled or out-of-range
/// field on any entity before modifying the world.
pub fn apply_multi(
    world: &mut World,
    entities: &[Entity],
    component: &str,
    source: &str,
    targets: &[String],
) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("inspector.fill_down").entered();
    if entities.is_empty() || entities.len() > MAX_ENTITIES {
        return Err(fail("entities must contain 1..=128 entities"));
    }
    let mut seen_entities = BTreeSet::new();
    for &entity in entities {
        if !seen_entities.insert(entity.to_bits()) {
            return Err(fail("entities must be distinct"));
        }
    }
    if targets.is_empty() || targets.len() > MAX_TARGETS {
        return Err(fail("targets must contain 1..=128 field names"));
    }
    let mut seen_targets = BTreeSet::new();
    for target in targets {
        if target == source || !seen_targets.insert(target) {
            return Err(fail("targets must be distinct and exclude source"));
        }
    }

    let sample = entities[0];
    let mut edited =
        crate::command::read_property(world, sample, component, "").map_err(|e| fail(e.to_string()))?;
    if !matches!(edited.reflect_ref(), ReflectRef::Struct(_)) {
        return Err(fail("fill-down requires a struct component"));
    }
    let (source_ref, _, source_blocked) = resolve_field(edited.as_ref(), source)?;
    if source_blocked {
        return Err(fail("source is hidden, read-only or disabled"));
    }
    let source_value =
        super::reflect_ui::clone_value(source_ref).ok_or_else(|| fail("source must be a reflected field"))?;
    let number = numeric(source_value.as_ref())
        .filter(|v| v.is_finite())
        .ok_or_else(|| fail("source must be a finite number"))?;

    // Validate every target on every entity before performing any write.
    for &entity in entities {
        let component_val = if entity == sample {
            None
        } else {
            Some(
                crate::command::read_property(world, entity, component, "")
                    .map_err(|e| fail(e.to_string()))?,
            )
        };
        let inspected = component_val.as_deref().unwrap_or(edited.as_ref());
        if !matches!(inspected.reflect_ref(), ReflectRef::Struct(_)) {
            return Err(fail("fill-down requires a struct component"));
        }
        let (_, _, src_blocked) = resolve_field(inspected, source)?;
        if src_blocked {
            return Err(fail("source is hidden, read-only or disabled"));
        }
        for target in targets {
            let (field, attrs, blocked) = resolve_field(inspected, target)?;
            if numeric(field).is_none() || field.reflect_type_path() != source_value.reflect_type_path() {
                return Err(fail(format!("{target} must have the source's numeric type")));
            }
            if blocked || attrs.range.as_ref().is_some_and(|range| !range.contains(&number)) {
                return Err(fail(format!(
                    "{target} is protected, disabled or outside its range"
                )));
            }
        }
    }

    for target in targets {
        resolve_field_mut(edited.as_mut(), target)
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
    let report = super::multi::commit_widget_changes(world, entities, component, edited.as_ref(), &changes)
        .map_err(|e| fail(e.to_string()))?;
    Ok(json!({ "filled": targets, "undo_depth": report.undo_depth }))
}

pub(super) fn apply_range(
    world: &mut World,
    entity: Entity,
    component: &str,
    source: &str,
    through: &str,
) -> Result<Value, RpcError> {
    apply_range_multi(world, &[entity], component, source, through)
}

pub(super) fn apply_range_multi(
    world: &mut World,
    entities: &[Entity],
    component: &str,
    source: &str,
    through: &str,
) -> Result<Value, RpcError> {
    let sample = *entities
        .first()
        .ok_or_else(|| fail("entities must contain 1..=128 entities"))?;
    let names = fields(world, sample, component);
    let from = names
        .iter()
        .position(|n| n == source)
        .ok_or_else(|| fail("source must be numeric"))?;
    let to = names
        .iter()
        .position(|n| n == through)
        .filter(|to| *to != from)
        .ok_or_else(|| fail("drop on a different numeric field"))?;
    let span: Vec<&String> = if to > from {
        names[from + 1..=to].iter().collect()
    } else {
        names[to..from].iter().rev().collect()
    };
    let source_value =
        crate::command::read_property(world, sample, component, source).map_err(|e| fail(e.to_string()))?;
    let targets: Vec<String> = span
        .into_iter()
        .filter(|name| {
            crate::command::read_property(world, sample, component, name)
                .ok()
                .is_some_and(|target| target.reflect_type_path() == source_value.reflect_type_path())
        })
        .cloned()
        .collect();
    apply_multi(world, entities, component, source, &targets)
}

/// Temporary per-frame hover state for painting the live drag-down highlight across stacked rows.
#[derive(Clone, Debug, Default)]
struct DragHover {
    entity: u64,
    component: String,
    source: String,
    hovered: String,
    order: Vec<String>,
}

fn hover_key() -> egui::Id {
    egui::Id::new("regia_editor::inspector::fill_down::drag_hover")
}

/// Records the ordered list of visible scalar numeric fields for active drag-range highlighting.
pub(crate) fn update_drag_order(ctx: &egui::Context, world: &World, entity: Entity, component: &str) {
    let Some(payload) = egui::DragAndDrop::payload::<(u64, String, String)>(ctx) else {
        ctx.data_mut(|d| d.remove_temp::<DragHover>(hover_key()));
        return;
    };
    if payload.0 != entity.to_bits() || payload.1 != component {
        return;
    }
    let order = fields(world, entity, component);
    ctx.data_mut(|d| {
        let hovered = d
            .get_temp::<DragHover>(hover_key())
            .filter(|h| h.entity == payload.0 && h.component == payload.1 && h.source == payload.2)
            .map(|h| h.hovered)
            .unwrap_or_else(|| payload.2.clone());
        d.insert_temp(
            hover_key(),
            DragHover {
                entity: payload.0,
                component: payload.1.clone(),
                source: payload.2.clone(),
                hovered,
                order,
            },
        );
    });
}

/// Notes that the pointer is hovering `field_path` during an active fill-down drag.
pub(crate) fn note_drag_hover(ctx: &egui::Context, entity: u64, component: &str, field_path: &str) {
    ctx.data_mut(|d| {
        if let Some(mut state) = d.get_temp::<DragHover>(hover_key())
            && state.entity == entity
            && state.component == component
        {
            state.hovered = field_path.to_owned();
            d.insert_temp(hover_key(), state);
        }
    });
}

/// Whether `field_path` lies within the currently dragged fill-down span (inclusive of source and
/// hovered target).
#[must_use]
pub(crate) fn in_active_drag_span(
    ctx: &egui::Context,
    entity: u64,
    component: &str,
    field_path: &str,
) -> bool {
    let Some(payload) = egui::DragAndDrop::payload::<(u64, String, String)>(ctx) else {
        return false;
    };
    if payload.0 != entity || payload.1 != component {
        return false;
    }
    if payload.2 == field_path {
        return true;
    }
    ctx.data(|d| {
        let Some(state) = d.get_temp::<DragHover>(hover_key()) else {
            return false;
        };
        if state.entity != entity || state.component != component || state.source != payload.2 {
            return false;
        }
        let Some(from) = state.order.iter().position(|n| n == &state.source) else {
            return false;
        };
        let Some(to) = state.order.iter().position(|n| n == &state.hovered) else {
            return false;
        };
        let Some(pos) = state.order.iter().position(|n| n == field_path) else {
            return false;
        };
        let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
        (lo..=hi).contains(&pos)
    })
}

/// Draws keyboard fill-down controls and drag handles for one entity's numeric fields.
pub fn controls(ui: &mut egui::Ui, world: &mut World, entity: Entity, component: &str) {
    controls_multi(ui, world, &[entity], component);
}

/// Draws keyboard fill-down controls and drag handles for one or more selected entities.
pub(crate) fn controls_multi(ui: &mut egui::Ui, world: &mut World, entities: &[Entity], component: &str) {
    let Some(&sample) = entities.first() else {
        return;
    };
    ui.push_id(("field-fill-down", sample.to_bits(), component), |ui| {
        let title = tr!("ed-inspector-fill-down-title", "Fill down numeric fields");
        egui::CollapsingHeader::new(super::reflect_ui::fit_title(ui, &title))
            .id_salt("fill-down-controls")
            .show(ui, |ui| {
                let _ = range_ui(ui, world, entities, component);
            });
    });
}

fn range_ui(
    ui: &mut egui::Ui,
    world: &mut World,
    entities: &[Entity],
    component: &str,
) -> Option<egui::Response> {
    let _span = tracing::trace_span!("inspector.fill_down_controls").entered();
    let sample = *entities.first()?;
    let names = fields(world, sample, component);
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
        "Shift-drag a numeric label across stacked fields, drag a handle, or choose a range and Apply."
    ));
    let from_combo = egui::ComboBox::from_id_salt("source")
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
    let from_spoken = tr!(
        "ed-inspector-fill-down-from-spoken",
        "Fill source field: { $field }",
        field = source
    );
    crate::a11y_audit::spoken_only(from_combo.response, egui::WidgetType::ComboBox, &from_spoken);

    let through_combo = egui::ComboBox::from_id_salt("end")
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
    let through_spoken = tr!(
        "ed-inspector-fill-down-through-spoken",
        "Fill end field: { $field }",
        field = end
    );
    crate::a11y_audit::spoken_only(
        through_combo.response,
        egui::WidgetType::ComboBox,
        &through_spoken,
    );

    let valid = names
        .iter()
        .position(|name| name == &source)
        .zip(names.iter().position(|name| name == &end))
        .is_some_and(|(from, through)| through != from);
    let apply = ui
        .add_enabled(
            valid,
            egui::Button::new(tr!("ed-inspector-fill-down-apply", "Apply fill down")),
        )
        .on_disabled_hover_text(tr!(
            "ed-inspector-fill-down-unavailable",
            "Choose a visible source and a different visible target."
        ));
    let mut pick = apply.clicked().then(|| (source.clone(), end.clone()));
    for name in &names {
        let handle_label = tr!(
            "ed-inspector-fill-down-handle",
            "Fill handle: { $field }",
            field = name
        );
        let r = ui.add(egui::Button::new(&handle_label).sense(egui::Sense::click_and_drag()));
        let r = crate::a11y_audit::spoken_only(r, egui::WidgetType::Button, &handle_label);
        r.dnd_set_drag_payload((sample.to_bits(), component.to_string(), name.clone()));
        if let Some(payload) = r.dnd_release_payload::<(u64, String, String)>()
            && payload.0 == sample.to_bits()
            && payload.1 == component
        {
            pick = Some((payload.2.clone(), name.clone()));
        }
    }
    ui.data_mut(|d| d.insert_temp(key, (source, end)));
    if let Some((from, to)) = pick
        && !ui.ctx().will_discard()
    {
        let result = apply_range_multi(world, entities, component, &from, &to);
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
    let has_entity = params.get("entity").is_some();
    let has_entities = params.get("entities").is_some();
    let entities = match (has_entity, has_entities) {
        (true, false) => {
            let entity = params
                .get("entity")
                .and_then(Value::as_u64)
                .and_then(crate::command::entity_from_bits)
                .ok_or_else(|| fail("entity must be valid entity bits"))?;
            vec![entity]
        }
        (false, true) => {
            let arr = params
                .get("entities")
                .and_then(Value::as_array)
                .ok_or_else(|| fail("entities must be an array of entity bits"))?;
            arr.iter()
                .map(|v| {
                    v.as_u64()
                        .and_then(crate::command::entity_from_bits)
                        .ok_or_else(|| fail("entities must contain valid entity bits"))
                })
                .collect::<Result<Vec<_>, _>>()?
        }
        _ => {
            return Err(fail("provide exactly one of entity or entities"));
        }
    };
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
    apply_multi(world, &entities, component, source, &targets)
}

/// Inspector fill-down protocol surface.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.field_fill_down",
            tool: "field_fill_down",
            description: "Copy a numeric source field (top-level or nested dotted path) to compatible fields of a component on one or more entities as one atomic undo step. Refuses protected, disabled, out-of-range or incompatible targets.",
            params: &[
                ParamSchema {
                    name: "entity",
                    kind: "number",
                    required: false,
                    description: "Entity bits (use either entity or entities)",
                },
                ParamSchema {
                    name: "entities",
                    kind: "array",
                    required: false,
                    description: "1..=128 distinct entity bits (first entity supplies the source value)",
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
                    description: "Numeric field path (top-level or nested dotted path)",
                },
                ParamSchema {
                    name: "targets",
                    kind: "array",
                    required: true,
                    description: "1..=128 distinct numeric field paths with the same concrete numeric type",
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

    thread_local! {
        #[cfg_attr(
            target_os = "android",
            expect(
                clippy::missing_const_for_thread_local,
                reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
            )
        )]
        static CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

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
                let _ = range_ui(ui, app.world_mut(), &[e], "Counted");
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
            range_ui(ui, app.world_mut(), &[e], "Conditional")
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
                    !range_ui(ui, app.world_mut(), &[e], "Conditional")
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
