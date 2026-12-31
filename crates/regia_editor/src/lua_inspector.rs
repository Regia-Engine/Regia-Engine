// SPDX-License-Identifier: MPL-2.0
//! The inspector drawer for Lua script components ([`regia_script_lua::LuaComponent`], ADR-3356):
//! typed widgets driven by the mod's declaration (defaults, ranges, enum options, asset filters),
//! reusing the panel's asset list. Edits replace the whole component through one `SetProperty`
//! command, so they are undoable like any inspector edit.
//!
//! The Inspector's search, **Modified only** and differs-only filters and field pins apply to the
//! declared properties: a property's row path is `props.<name>` (the reflect path of its value in
//! the component's map), its baseline is the declaration's default (the prefab template's value
//! for a prefab member), and its pin is kept under the component type as `<declaration>.<name>`,
//! so two script components with a property of the same name pin separately.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use regia_app::prelude::*;
use regia_ecs::reflect::{FromReflect, PartialReflect};
use regia_script_lua::{ComponentDecl, LuaComponent, LuaMods, LuaValue, PropDecl, PropType, ScriptValue};

use crate::dnd::ContentKind;
use crate::inspector::Change;
use crate::inspector::search::{InspectorSearch, PathSet, RowFilter, field_match, highlighted};

/// The reflected type path the panel special-cases.
pub(crate) const TYPE_PATH: &str = "regia_script_lua::components::LuaComponent";

/// The loaded declaration called `name`, cloned out of its mod's Lua state.
pub(crate) fn declaration(world: &World, name: &str) -> Option<ComponentDecl> {
    world.get_resource::<LuaMods>().and_then(|mods| {
        mods.iter()
            .find_map(|m| m.components().into_iter().find(|decl| decl.name == name))
    })
}

/// The row path of property `name` (the filters' path for it).
#[must_use]
pub(crate) fn prop_path(name: &str) -> String {
    format!("props.{name}")
}

/// The pin path of property `prop` of declaration `decl` (kept under [`TYPE_PATH`]).
#[must_use]
pub(crate) fn pin_path(decl: &str, prop: &str) -> String {
    format!("{decl}.{prop}")
}

/// The property values **Modified only** compares `component` with: the prefab template's when
/// `entity` is a prefab member whose template holds the same script component, otherwise the
/// declaration's defaults.
fn baseline_props(
    world: &World,
    entity: Entity,
    component: &LuaComponent,
    decl: &ComponentDecl,
) -> BTreeMap<String, LuaValue> {
    if let Some((crate::inspector::defaults::BaselineSource::Prefab, base)) =
        crate::inspector::defaults::baseline(world, entity, TYPE_PATH)
        && let Some(base) = LuaComponent::from_reflect(base.as_ref())
        && base.decl == component.decl
    {
        return base.props;
    }
    decl.props
        .iter()
        .map(|prop| (prop.name.clone(), LuaValue::from_script(&prop.initial())))
        .collect()
}

/// The row paths of `component`'s properties whose value differs from the baseline (see
/// [`baseline_props`]); `None` when `value` is not a script component or its mod is not loaded.
#[must_use]
pub(crate) fn modified_props(
    world: &World,
    entity: Entity,
    value: &dyn PartialReflect,
) -> Option<BTreeSet<String>> {
    let component = value.try_downcast_ref::<LuaComponent>()?;
    let decl = declaration(world, &component.decl)?;
    Some(modified_of(
        component,
        &decl,
        &baseline_props(world, entity, component, &decl),
    ))
}

fn modified_of(
    component: &LuaComponent,
    decl: &ComponentDecl,
    base: &BTreeMap<String, LuaValue>,
) -> BTreeSet<String> {
    decl.props
        .iter()
        .filter(|prop| component.props.get(&prop.name) != base.get(&prop.name))
        .map(|prop| prop_path(&prop.name))
        .collect()
}

/// The row paths of the properties of `sample` whose value is not the same on every one of
/// `others` (the differs-only filter on a multi-selection).
#[must_use]
pub(crate) fn differing_props(
    sample: &dyn PartialReflect,
    others: &[&dyn PartialReflect],
) -> Option<BTreeSet<String>> {
    let sample = sample.try_downcast_ref::<LuaComponent>()?;
    let mut out = BTreeSet::new();
    for other in others {
        let Some(other) = other.try_downcast_ref::<LuaComponent>() else {
            continue;
        };
        let names: BTreeSet<&String> = sample.props.keys().chain(other.props.keys()).collect();
        for name in names {
            if sample.props.get(name) != other.props.get(name) {
                out.insert(prop_path(name));
            }
        }
    }
    Some(out)
}

/// The Inspector's row filter of a script component under `search`, by property (see the module
/// docs); `None` when `value` is not a script component or its mod is not loaded, so the caller
/// falls back to the reflected rows.
#[must_use]
pub(crate) fn row_filter(
    world: &World,
    entity: Entity,
    value: &dyn PartialReflect,
    search: &InspectorSearch,
) -> Option<RowFilter> {
    let component = value.try_downcast_ref::<LuaComponent>()?;
    let decl = declaration(world, &component.decl)?;
    let mut filter = RowFilter::default();
    if search.searching() {
        let mut hits = BTreeSet::new();
        for prop in &decl.props {
            if let Some(positions) = field_match(&decl.name, &prop.name, &prop.name, &search.query) {
                let path = prop_path(&prop.name);
                filter.highlights.insert(path.clone(), positions);
                hits.insert(path);
            }
        }
        filter.search = Some(PathSet::new(hits));
    }
    if search.modified_only {
        let base = baseline_props(world, entity, component, &decl);
        filter.modified = Some(PathSet::new(modified_of(component, &decl, &base)));
    }
    if search.differs_only {
        // One holder: no property differs across the selection.
        filter.differs = Some(PathSet::default());
    }
    Some(filter)
}

/// Draws one entity's script component and returns the edits made (one whole-component change).
/// Rows `filter` hides are skipped; pinned properties also show in a Pinned section on top, and
/// each property's label menu pins or unpins it (view state, off the undo stack).
pub(crate) fn component_ui(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    value: &mut dyn PartialReflect,
    assets: &Arc<[(String, ContentKind)]>,
    filter: Option<&RowFilter>,
) -> Vec<Change> {
    let Some(component) = value.try_downcast_mut::<LuaComponent>() else {
        return Vec::new();
    };
    // The declaration lives in the mod's Lua state; clone it out so the world is free below.
    let decl = declaration(world, &component.decl);
    let Some(decl) = decl else {
        ui.weak(tr!(
            "ed-lua-inspector-script-component-its-mod-is",
            "script component `{ $decl }` — its mod is not loaded; values cannot be edited",
            decl = component.decl
        ));
        return Vec::new();
    };
    ui.weak(tr!(
        "ed-lua-inspector-declared-by",
        "declared by { $mod_id }",
        mod_id = decl.mod_id
    ));
    let pins: BTreeSet<String> = world
        .get_resource::<crate::inspector::pinned::InspectorPins>()
        .map(|pins| pins.paths(TYPE_PATH).iter().cloned().collect())
        .unwrap_or_default();
    let visible = |prop: &PropDecl| filter.is_none_or(|filter| filter.row_visible(&prop_path(&prop.name)));
    let mut edited = false;
    let mut pin_requests: Vec<(String, bool)> = Vec::new();
    let mut live_tune: Vec<String> = Vec::new();
    let pinned: Vec<&PropDecl> = decl
        .props
        .iter()
        .filter(|prop| pins.contains(&pin_path(&decl.name, &prop.name)) && visible(prop))
        .collect();
    if !pinned.is_empty() {
        egui::CollapsingHeader::new(tr!("ed-lua-inspector-pinned", "Pinned"))
            .id_salt(("inspector_pinned", TYPE_PATH, &decl.name))
            .default_open(true)
            .show(ui, |ui| {
                for prop in pinned {
                    let row = PropRow {
                        decl: &decl,
                        prop,
                        pinned: true,
                        filter,
                    };
                    edited |= row.ui(ui, world, component, assets, &mut pin_requests, &mut live_tune);
                }
            });
    }
    for prop in decl.props.iter().filter(|prop| visible(prop)) {
        let pinned = pins.contains(&pin_path(&decl.name, &prop.name));
        let row = PropRow {
            decl: &decl,
            prop,
            pinned,
            filter,
        };
        edited |= row.ui(ui, world, component, assets, &mut pin_requests, &mut live_tune);
    }
    // A pin pick is an input event (one pass only) and setting a pin is idempotent.
    for (path, on) in pin_requests {
        if let Err(err) = crate::inspector::pinned::set_pin(world, TYPE_PATH, &path, on) {
            tracing::warn!(target: "regia_editor", "pin script property: {err}");
        }
    }
    // A live-tuning pin writes a file, so the discarded layout pass must not run it.
    if !ui.ctx().will_discard() && !live_tune.is_empty() {
        crate::tune_pins::pin_lua_properties(world, entity, &decl.name, &live_tune);
    }
    if !edited {
        return Vec::new();
    }
    vec![Change {
        path: String::new(),
        discrete: false,
    }]
}

/// One property row: its label (search highlight, pin menu) and its widget.
struct PropRow<'a> {
    decl: &'a ComponentDecl,
    prop: &'a PropDecl,
    pinned: bool,
    filter: Option<&'a RowFilter>,
}

impl PropRow<'_> {
    /// Draws the row; returns whether the value was edited. A pin pick is pushed to `pins`.
    fn ui(
        &self,
        ui: &mut egui::Ui,
        world: &mut World,
        component: &mut LuaComponent,
        assets: &Arc<[(String, ContentKind)]>,
        pins: &mut Vec<(String, bool)>,
        live_tune: &mut Vec<String>,
    ) -> bool {
        let path = prop_path(&self.prop.name);
        let positions = self
            .filter
            .and_then(|filter| filter.highlights.get(&path))
            .map_or(&[][..], Vec::as_slice);
        ui.horizontal(|ui| {
            let label = highlighted(ui, &self.prop.name, positions);
            let response = ui.add(egui::Label::new(label).sense(egui::Sense::click()));
            crate::inspector::reflect_ui::field_context_menu(&response, |ui| {
                let text = if self.pinned {
                    tr!("ed-lua-inspector-unpin-from-top", "Unpin from top")
                } else {
                    tr!("ed-lua-inspector-pin-to-top", "Pin to top")
                };
                if crate::agent_parity::action_button_text(
                    ui,
                    &crate::agent_parity::INSPECTOR_PIN_FIELD,
                    text,
                )
                .clicked()
                {
                    pins.push((pin_path(&self.decl.name, &self.prop.name), !self.pinned));
                    ui.close();
                }
                if matches!(self.prop.ty, PropType::Number | PropType::Bool)
                    && crate::agent_parity::action_button(ui, &crate::agent_parity::LIVE_TUNING_PIN_FIELD)
                        .clicked()
                {
                    live_tune.push(self.prop.name.clone());
                    ui.close();
                }
            });
            prop_ui(ui, world, component, self.prop, assets)
        })
        .inner
    }
}

/// One property's widget, writing into the component's value map.
fn prop_ui(
    ui: &mut egui::Ui,
    world: &mut World,
    component: &mut LuaComponent,
    prop: &regia_script_lua::PropDecl,
    assets: &Arc<[(String, ContentKind)]>,
) -> bool {
    let current = component.props.get(&prop.name).cloned().unwrap_or(LuaValue::Nil);
    match prop.ty {
        PropType::Number => {
            let LuaValue::Number(mut n) = current else {
                return false;
            };
            let speed = prop.step.unwrap_or(0.01);
            let response = crate::inspector::number_steps::drag(ui, &mut n, speed, |ui, n| {
                let mut widget = egui::DragValue::new(n).speed(speed);
                if let (Some(min), Some(max)) = (prop.min, prop.max) {
                    widget = widget.range(min..=max);
                }
                ui.add(widget)
            });
            if response.changed() {
                let coerced = prop
                    .coerce(ScriptValue::Number(n))
                    .unwrap_or(ScriptValue::Number(n));
                if let ScriptValue::Number(n) = coerced {
                    component.props.insert(prop.name.clone(), LuaValue::Number(n));
                    return true;
                }
            }
            false
        }
        PropType::Bool => {
            let LuaValue::Bool(mut b) = current else {
                return false;
            };
            if ui.checkbox(&mut b, "").changed() {
                component.props.insert(prop.name.clone(), LuaValue::Bool(b));
                return true;
            }
            false
        }
        PropType::String => {
            let LuaValue::String(mut s) = current else {
                return false;
            };
            let changed = if prop.multiline {
                ui.add(egui::TextEdit::multiline(&mut s).desired_rows(3))
                    .changed()
            } else {
                ui.add(crate::controls::floor_singleline(ui, &mut s).desired_width(160.0))
                    .changed()
            };
            if changed {
                component.props.insert(prop.name.clone(), LuaValue::String(s));
                return true;
            }
            false
        }
        PropType::Asset => {
            let LuaValue::String(mut s) = current else {
                return false;
            };
            let filter = prop.filter.clone().unwrap_or_default();
            let current_value = s.clone();
            let choices: Vec<&str> = assets
                .iter()
                .filter(|(path, kind)| crate::inspector::impls::asset_matches(&filter, path, *kind))
                .map(|(path, _)| path.as_str())
                .collect();
            let changed = ui
                .add(
                    crate::inspector::dropdown::DropDownBox::from_iter(
                        choices,
                        ui.id().with(("script_asset", &prop.name)),
                        &mut s,
                        |ui, text| ui.selectable_label(text == current_value, text),
                    )
                    .hint_text(&filter)
                    .filter_by_input(false)
                    .desired_width(180.0),
                )
                .changed();
            if changed {
                component.props.insert(prop.name.clone(), LuaValue::String(s));
                return true;
            }
            false
        }
        PropType::Vec3 => {
            let LuaValue::Vec3(mut v) = current else {
                return false;
            };
            let mut changed = false;
            for (index, prefix) in v.iter_mut().zip(["x ", "y ", "z "]) {
                changed |= crate::inspector::number_steps::drag(ui, index, 0.01, |ui, v| {
                    ui.add(egui::DragValue::new(v).speed(0.01).prefix(prefix))
                })
                .changed();
            }
            if changed {
                component.props.insert(prop.name.clone(), LuaValue::Vec3(v));
                return true;
            }
            false
        }
        PropType::Color => {
            // Stored as a list of four linear channels.
            let mut rgba = match &current {
                LuaValue::List(items) => {
                    let mut channels = [1.0f32; 4];
                    for (index, item) in items.iter().take(4).enumerate() {
                        if let LuaValue::Number(n) = item {
                            channels[index] = *n as f32;
                        }
                    }
                    channels
                }
                _ => [1.0; 4],
            };
            let mut srgb = [
                crate::inspector::linear_to_srgb_u8(rgba[0]),
                crate::inspector::linear_to_srgb_u8(rgba[1]),
                crate::inspector::linear_to_srgb_u8(rgba[2]),
                (rgba[3].clamp(0.0, 1.0) * 255.0).round() as u8,
            ];
            let picker = ui.color_edit_button_srgba_unmultiplied(&mut srgb);
            let mut numbers_changed = false;
            for (channel, prefix) in rgba.iter_mut().zip(["r ", "g ", "b ", "a "]) {
                numbers_changed |= crate::inspector::number_steps::drag(ui, channel, 0.01, |ui, v| {
                    ui.add(
                        egui::DragValue::new(v)
                            .speed(0.01)
                            .range(0.0..=f32::MAX)
                            .prefix(prefix),
                    )
                })
                .changed();
            }
            let next: [f32; 4] = if picker.changed() {
                [
                    crate::inspector::srgb8_to_linear(srgb[0]),
                    crate::inspector::srgb8_to_linear(srgb[1]),
                    crate::inspector::srgb8_to_linear(srgb[2]),
                    f32::from(srgb[3]) / 255.0,
                ]
            } else if numbers_changed {
                rgba
            } else {
                return false;
            };
            component.props.insert(
                prop.name.clone(),
                LuaValue::List(next.iter().map(|c| LuaValue::Number(f64::from(*c))).collect()),
            );
            true
        }
        PropType::Entity => {
            let bits = match current {
                LuaValue::Entity(bits) => Some(bits),
                _ => None,
            };
            let name = bits
                .and_then(Entity::try_from_bits)
                .and_then(|entity| world.get::<regia_scene::components::Name>(entity))
                .map(|name| name.as_str().to_owned());
            let mut cleared = false;
            match (&bits, name) {
                (Some(bits), Some(name)) => {
                    ui.weak(format!("{name} ({bits})"));
                }
                (Some(bits), None) => {
                    ui.weak(tr!("ed-lua-inspector-entity", "entity { $bits }", bits = bits));
                }
                _ => {
                    ui.weak(tr!("ed-lua-inspector-none", "none"));
                }
            }
            if bits.is_some()
                && ui
                    .add(crate::controls::floor_button(
                        ui,
                        tr!("ed-lua-inspector-clear", "clear"),
                    ))
                    .clicked()
            {
                cleared = true;
            }
            if cleared {
                component.props.insert(prop.name.clone(), LuaValue::Nil);
                return true;
            }
            false
        }
        PropType::Enum => {
            let LuaValue::String(mut s) = current else {
                return false;
            };
            let id = ui.id().with(("script_enum", &prop.name));
            let mut changed = false;
            egui::ComboBox::from_id_salt(id)
                .selected_text(&s)
                .show_ui(ui, |ui| {
                    for option in &prop.options {
                        changed |= ui.selectable_value(&mut s, option.clone(), option).changed();
                    }
                });
            if changed {
                component.props.insert(prop.name.clone(), LuaValue::String(s));
                return true;
            }
            false
        }
    }
}
