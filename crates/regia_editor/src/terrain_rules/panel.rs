// SPDX-License-Identifier: MPL-2.0
//! The terrain rule list, input ranges and live bounded mask/result images.
use super::{TerrainRules, operate_layers, operate_scatter, tick_job};
use regia_app::prelude::*;
use regia_terrain::rules::{InputRange, LayerRule, RuleInput, ScatterRule, TerrainRuleSet};
use serde_json::{Value, json};

#[derive(Resource, Default, Clone)]
struct Panel {
    scatter: bool,
    selected: usize,
    live: bool,
    path: String,
    message: String,
    result: Option<egui::TextureHandle>,
    mask: Option<egui::TextureHandle>,
    job: Option<String>,
    dirty: bool,
}
pub(super) fn state(world: &World) -> Value {
    world.get_resource::<Panel>().map_or_else(
        || json!({"scatter":false,"live_preview":true,"rule":0,"path":"assets/maps/terrain.layerrules.ron"}),
        |s| json!({"scatter":s.scatter,"live_preview":s.live,"rule":s.selected,"path":s.path}),
    )
}
pub(super) fn configure(world: &mut World, p: &Value) -> Result<(), regia_agent::protocol::RpcError> {
    if !["scatter", "live_preview", "rule", "path"]
        .iter()
        .any(|key| p.get(*key).is_some())
    {
        return Ok(());
    }
    let mut next = world.remove_resource::<Panel>().unwrap_or_else(|| Panel {
        live: true,
        path: "assets/maps/terrain.layerrules.ron".into(),
        ..Default::default()
    });
    let before = next.clone();
    let result = (|| {
        if let Some(v) = p.get("scatter") {
            next.scatter = v
                .as_bool()
                .ok_or_else(|| super::source::error("scatter must be boolean"))?;
        }
        if let Some(v) = p.get("live_preview") {
            next.live = v
                .as_bool()
                .ok_or_else(|| super::source::error("live_preview must be boolean"))?;
        }
        if let Some(v) = p.get("rule") {
            next.selected = v
                .as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .filter(|v| *v < 64)
                .ok_or_else(|| super::source::error("rule must be 0..63"))?;
        }
        if let Some(v) = p.get("path") {
            next.path = v
                .as_str()
                .ok_or_else(|| super::source::error("path must be a string"))?
                .to_owned();
        }
        next.dirty = true;
        Ok(())
    })();
    world.insert_resource(if result.is_ok() { next } else { before });
    result
}

fn number(ui: &mut egui::Ui, label: &str, v: &mut f32) -> bool {
    ui.horizontal(|ui| {
        ui.label(label);
        let r = ui.add(egui::DragValue::new(v).speed(0.05));
        let changed = r.changed();
        crate::a11y_audit::named_drag_value(r, label, f64::from(*v));
        changed
    })
    .inner
}
fn input_ranges(ui: &mut egui::Ui, ranges: &mut Vec<InputRange>, scatter: bool) -> bool {
    let mut changed = false;
    let mut remove = None;
    for (index, range) in ranges.iter_mut().enumerate() {
        ui.push_id(index, |ui| {
            ui.horizontal(|ui| {
                egui::ComboBox::from_label(tr!("ed-terrain-rules-input", "Input"))
                    .selected_text(range.input.name())
                    .show_ui(ui, |ui| {
                        for input in [
                            RuleInput::Height,
                            RuleInput::Slope,
                            RuleInput::Aspect,
                            RuleInput::Curvature,
                            RuleInput::Flow,
                            RuleInput::Deposition,
                            RuleInput::LooseMaterial,
                            RuleInput::SnowCoverage,
                            RuleInput::SandCoverage,
                            RuleInput::Wetness,
                            RuleInput::Noise,
                        ] {
                            changed |= ui
                                .selectable_value(&mut range.input, input, input.name())
                                .changed();
                        }
                        if scatter {
                            for layer in 0..8 {
                                let input = RuleInput::LayerWeight(layer);
                                changed |= ui
                                    .selectable_value(&mut range.input, input, input.name())
                                    .changed();
                            }
                        }
                    });
                if ui
                    .button(tr!("ed-terrain-rules-remove-range", "Remove range"))
                    .clicked()
                {
                    remove = Some(index);
                }
            });
            changed |= number(ui, &tr!("ed-terrain-rules-minimum", "Minimum"), &mut range.min);
            changed |= number(ui, &tr!("ed-terrain-rules-maximum", "Maximum"), &mut range.max);
            changed |= number(
                ui,
                &tr!("ed-terrain-rules-inside-falloff", "Inside falloff"),
                &mut range.falloff,
            );
        });
    }
    if let Some(index) = remove {
        ranges.remove(index);
        changed = true;
    }
    if ui
        .button(tr!("ed-terrain-rules-add-input-range", "Add input range"))
        .clicked()
    {
        ranges.push(InputRange {
            input: RuleInput::Slope,
            min: 0.0,
            max: 1.6,
            falloff: 0.0,
        });
        changed = true;
    }
    changed
}
fn recipe_ui(ui: &mut egui::Ui, recipe: &mut TerrainRuleSet, state: &mut Panel) -> bool {
    let mut changed = false;
    let mut reordered = false;
    ui.horizontal(|ui| {
        ui.label(tr!("ed-terrain-rules-seed", "Seed"));
        let response = ui.add(egui::DragValue::new(&mut recipe.seed));
        changed |= response.changed();
        crate::a11y_audit::named_drag_value(
            response,
            &tr!("ed-terrain-rules-rule-seed", "Rule seed"),
            recipe.seed as f64,
        );
        ui.label(tr!("ed-terrain-rules-fallback-layer", "Fallback layer"));
        let response = ui.add(egui::DragValue::new(&mut recipe.fallback_layer).range(0..=7));
        changed |= response.changed();
        crate::a11y_audit::named_drag_value(
            response,
            &tr!("ed-terrain-rules-fallback-layer", "Fallback layer"),
            f64::from(recipe.fallback_layer),
        );
    });
    ui.horizontal(|ui| {
        ui.selectable_value(
            &mut state.scatter,
            false,
            tr!("ed-terrain-rules-material-layers", "Material layers"),
        );
        ui.selectable_value(
            &mut state.scatter,
            true,
            tr!("ed-terrain-rules-scatter", "Scatter"),
        );
        ui.checkbox(
            &mut state.live,
            tr!("ed-terrain-rules-live-preview", "Live preview"),
        );
    });
    let count = if state.scatter {
        recipe.scatter.len()
    } else {
        recipe.layers.len()
    };
    state.selected = state.selected.min(count.saturating_sub(1));
    for index in 0..count {
        let name = if state.scatter {
            &recipe.scatter[index].name
        } else {
            &recipe.layers[index].name
        };
        if ui
            .selectable_label(index == state.selected, format!("{}: {name}", index + 1))
            .clicked()
        {
            state.selected = index;
            state.dirty = true;
        }
    }
    ui.horizontal(|ui| {
        if ui.button(tr!("ed-terrain-rules-add-rule", "Add rule")).clicked() {
            if state.scatter {
                recipe.scatter.push(ScatterRule::default());
                state.selected = recipe.scatter.len() - 1;
            } else {
                recipe.layers.push(LayerRule::default());
                state.selected = recipe.layers.len() - 1;
            }
            changed = true;
            reordered = true;
        }
        if ui
            .add_enabled(
                count > 0,
                egui::Button::new(tr!("ed-terrain-rules-remove-rule", "Remove rule")),
            )
            .clicked()
        {
            if state.scatter {
                recipe.scatter.remove(state.selected);
            } else {
                recipe.layers.remove(state.selected);
            }
            changed = true;
            reordered = true;
        }
        if ui
            .add_enabled(
                count > 0 && state.selected > 0,
                egui::Button::new(tr!("ed-terrain-rules-move-rule-up", "Move rule up")),
            )
            .clicked()
        {
            if state.scatter {
                recipe.scatter.swap(state.selected, state.selected - 1);
            } else {
                recipe.layers.swap(state.selected, state.selected - 1);
            }
            state.selected -= 1;
            changed = true;
            reordered = true;
        }
        if ui
            .add_enabled(
                state.selected + 1 < count,
                egui::Button::new(tr!("ed-terrain-rules-move-rule-down", "Move rule down")),
            )
            .clicked()
        {
            if state.scatter {
                recipe.scatter.swap(state.selected, state.selected + 1);
            } else {
                recipe.layers.swap(state.selected, state.selected + 1);
            }
            state.selected += 1;
            changed = true;
            reordered = true;
        }
    });
    let count = if state.scatter {
        recipe.scatter.len()
    } else {
        recipe.layers.len()
    };
    if state.selected < count {
        if state.scatter {
            let rule = &mut recipe.scatter[state.selected];
            let response = ui.add(crate::controls::floor_text_line(ui, &mut rule.name));
            changed |= response.changed();
            crate::a11y_audit::name(
                response,
                egui::WidgetType::TextEdit,
                &tr!("ed-terrain-rules-scatter-rule-name", "Scatter rule name"),
            );
            ui.label(tr!("ed-terrain-rules-rule-order", "Rule order"));
            let response = ui.add(egui::DragValue::new(&mut rule.order));
            changed |= response.changed();
            crate::a11y_audit::named_drag_value(
                response,
                &tr!("ed-terrain-rules-rule-order", "Rule order"),
                f64::from(rule.order),
            );
            ui.label(tr!(
                "ed-terrain-rules-existing-scatter-class",
                "Existing scatter class"
            ));
            let response = ui.add(crate::controls::floor_text_line(ui, &mut rule.class));
            changed |= response.changed();
            crate::a11y_audit::name(
                response,
                egui::WidgetType::TextEdit,
                &tr!("ed-terrain-rules-scatter-class", "Scatter class"),
            );
            changed |= number(
                ui,
                &tr!("ed-terrain-rules-minimum-spacing", "Minimum spacing (m)"),
                &mut rule.min_spacing,
            );
            changed |= number(
                ui,
                &tr!("ed-terrain-rules-exclusion-radius", "Exclusion radius (m)"),
                &mut rule.exclusion_radius,
            );
            changed |= number(
                ui,
                &tr!("ed-terrain-rules-density", "Density (0 to 1)"),
                &mut rule.density,
            );
            changed |= input_ranges(ui, &mut rule.ranges, true);
        } else {
            let rule = &mut recipe.layers[state.selected];
            let response = ui.add(crate::controls::floor_text_line(ui, &mut rule.name));
            changed |= response.changed();
            crate::a11y_audit::name(
                response,
                egui::WidgetType::TextEdit,
                &tr!("ed-terrain-rules-layer-rule-name", "Layer rule name"),
            );
            ui.label(tr!("ed-terrain-rules-rule-order", "Rule order"));
            let response = ui.add(egui::DragValue::new(&mut rule.order));
            changed |= response.changed();
            crate::a11y_audit::named_drag_value(
                response,
                &tr!("ed-terrain-rules-rule-order", "Rule order"),
                f64::from(rule.order),
            );
            ui.label(tr!("ed-terrain-rules-target-layer", "Target layer"));
            let response = ui.add(egui::DragValue::new(&mut rule.target_layer).range(0..=7));
            changed |= response.changed();
            crate::a11y_audit::named_drag_value(
                response,
                &tr!("ed-terrain-rules-target-layer", "Target layer"),
                f64::from(rule.target_layer),
            );
            changed |= number(
                ui,
                &tr!("ed-terrain-rules-contribution-weight", "Contribution weight"),
                &mut rule.weight,
            );
            changed |= input_ranges(ui, &mut rule.ranges, false);
        }
    }
    if reordered {
        for (i, rule) in recipe.layers.iter_mut().enumerate() {
            rule.order = i as i32;
        }
        for (i, rule) in recipe.scatter.iter_mut().enumerate() {
            rule.order = i as i32;
        }
    }
    changed
}
fn images(ui: &mut egui::Ui, state: &mut Panel, result: &Value) {
    let width = result["width"].as_u64().unwrap_or(0) as usize;
    let height = result["height"].as_u64().unwrap_or(0) as usize;
    if width == 0 || height == 0 || width > 128 || height > 128 {
        return;
    }
    let bytes = |field: &str| {
        result[field]
            .as_array()
            .map(|v| {
                v.iter()
                    .map(|n| n.as_u64().unwrap_or(0) as u8)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let rgba = bytes("rgba");
    let mask = bytes("mask");
    if rgba.len() == width * height * 4 && mask.len() == width * height {
        state.result = Some(ui.ctx().load_texture(
            "terrain-rule-result",
            egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba),
            egui::TextureOptions::NEAREST,
        ));
        state.mask = Some(ui.ctx().load_texture(
            "terrain-rule-mask",
            egui::ColorImage::from_gray([width, height], &mask),
            egui::TextureOptions::NEAREST,
        ));
    }
}
/// Terrain tools list for material/scatter rules, live mask/result previews and undoable baking.
pub fn panel(ui: &mut egui::Ui, world: &mut World, entity: Option<Entity>) {
    let _span = tracing::trace_span!("terrain_rule_panel").entered();
    tick_job(world);
    let mut state = world.remove_resource::<Panel>().unwrap_or_else(|| Panel {
        live: true,
        path: "assets/maps/terrain.layerrules.ron".into(),
        ..Default::default()
    });
    ui.collapsing(
        tr!(
            "ed-terrain-rules-layer-and-scatter-rules",
            "Layer and scatter rules"
        ),
        |ui| {
            let Some(e) = entity else {
                ui.label(tr!("ed-terrain-rules-no-terrain", "No terrain in the level."));
                return;
            };
            let mut recipe = world
                .get::<TerrainRules>(e)
                .map(|r| r.0.clone())
                .unwrap_or_default();
            let before_scatter = state.scatter;
            let changed = recipe_ui(ui, &mut recipe, &mut state);
            state.dirty |= before_scatter != state.scatter;
            if changed {
                match operate_layers(
                    world,
                    &json!({"entity":e.to_bits(),"op":"configure","rules":recipe}),
                ) {
                    Ok(_) => state.dirty = true,
                    Err(err) => state.message = err.message,
                }
            }
            let mut op = None;
            ui.horizontal(|ui| {
                if ui
                    .button(tr!(
                        "ed-terrain-rules-preview-rule-and-result",
                        "Preview rule and result"
                    ))
                    .clicked()
                {
                    op = Some("preview");
                }
                if ui
                    .button(tr!("ed-terrain-rules-bake-rules", "Bake rules"))
                    .clicked()
                {
                    op = Some("apply");
                }
                if ui
                    .button(tr!("ed-terrain-rules-cancel-rule-bake", "Cancel rule bake"))
                    .clicked()
                {
                    op = Some("cancel");
                }
            });
            ui.horizontal(|ui| {
                let response = ui.add(crate::controls::floor_text_line(ui, &mut state.path));
                crate::a11y_audit::name(
                    response,
                    egui::WidgetType::TextEdit,
                    &tr!("ed-terrain-rules-rule-file", "Terrain rule file"),
                );
                if ui
                    .button(tr!("ed-terrain-rules-load-rules", "Load rules"))
                    .clicked()
                {
                    op = Some("load");
                }
                if ui
                    .button(tr!("ed-terrain-rules-save-rules", "Save rules"))
                    .clicked()
                {
                    op = Some("save");
                }
            });
            let run = if state.scatter {
                operate_scatter
            } else {
                operate_layers
            };
            let running = super::bake::running(world);
            if state.live && state.dirty && !running && op.is_none() {
                op = Some("preview");
            }
            if let Some(op) = op {
                let mut request = json!({"entity":e.to_bits(),"op":op,"path":state.path});
                let count = if state.scatter {
                    recipe.scatter.len()
                } else {
                    recipe.layers.len()
                };
                if state.selected < count {
                    request["rule"] = json!(state.selected);
                }
                match run(world, &request) {
                    Ok(value) => {
                        state.message = value.to_string();
                        if op == "preview" || op == "apply" {
                            state.dirty = false;
                        }
                    }
                    Err(err) => {
                        state.message = err.message;
                        state.dirty = false;
                    }
                }
            }
            if running {
                crate::brand_motion::working(
                    ui,
                    "terrain-rules",
                    Some(tr!("ed-terrain-rules-baking", "Baking terrain rules…").as_str()),
                );
                ui.label(tr!("ed-terrain-rules-baking", "Baking terrain rules…"));
            }
            if let Some(last) = world.get_resource::<super::bake::LastJob>() {
                let status = &last.0;
                if status["state"] == "done"
                    && status["result"]["entity"] == e.to_bits()
                    && status["result"]["scatter"] == state.scatter
                {
                    let job = status["job"].as_str();
                    if state.job.as_deref() != job {
                        images(ui, &mut state, &status["result"]);
                        state.job = job.map(str::to_owned);
                    }
                    ui.label(tr!(
                        "ed-terrain-rules-skipped-rules",
                        "Skipped rules: { $missing }",
                        missing = status["result"]["missing"]
                    ));
                    if let Some(count) = status["result"]["count"].as_u64() {
                        ui.label(tr!(
                            "ed-terrain-rules-instances",
                            "{ $count ->\n    [one] { $count } instance\n   *[other] { $count } instances\n}",
                            count = count
                        ));
                    }
                } else if status["state"] == "failed" {
                    state.message = status["error"].to_string();
                }
            }
            ui.horizontal(|ui| {
                if let Some(texture) = &state.mask {
                    ui.vertical(|ui| {
                        ui.label(tr!("ed-terrain-rules-selected-rule-mask", "Selected rule mask"));
                        ui.image((texture.id(), egui::vec2(160.0, 160.0)));
                    });
                }
                if let Some(texture) = &state.result {
                    ui.vertical(|ui| {
                        ui.label(tr!("ed-terrain-rules-baked-result", "Baked result"));
                        ui.image((texture.id(), egui::vec2(160.0, 160.0)));
                    });
                }
            });
            ui.label(&state.message);
        },
    );
    world.insert_resource(state);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terrain_rule_panel_controls_are_named_and_configuration_is_queryable() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        let mut world = World::new();
        let map = regia_terrain::TerrainMap::from_heights(9, 9, vec![0.0; 81], 8.0, 8.0, 0.0).expect("map");
        let terrain = regia_terrain::Terrain::new(
            &map.to_heightfield(),
            8.0,
            8.0,
            0.0,
            Default::default(),
            1,
            Default::default(),
        )
        .expect("terrain");
        let e = world.spawn(terrain).id();
        let context = egui::Context::default();
        context.all_styles_mut(|style| style.animation_time = 0.0);
        let mut draw = |ui: &mut egui::Ui| {
            egui::CentralPanel::default().show(ui, |ui| panel(ui, &mut world, Some(e)));
        };
        tab_to(
            &context,
            [1200.0, 2000.0],
            "Layer and scatter rules",
            false,
            16,
            &mut draw,
        );
        frame(
            &context,
            [1200.0, 2000.0],
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            &mut draw,
        );
        let tree = frame(&context, [1200.0, 2000.0], vec![], &mut draw);
        assert!(
            crate::a11y_audit::unnamed_widgets(&tree).is_empty(),
            "{:?}",
            crate::a11y_audit::widget_names(&tree)
        );
        assert!(
            crate::a11y_audit::widget_names(&tree)
                .iter()
                .any(|(_, name)| name == "Rule seed"),
            "expanded rule controls are present"
        );
        configure(
            &mut world,
            &json!({"live_preview":false,"scatter":true,"rule":2,"path":"assets/test.layerrules.ron"}),
        )
        .expect("tool state");
        assert_eq!(state(&world)["scatter"], true);
        assert_eq!(state(&world)["rule"], 2);
        assert_eq!(state(&world)["live_preview"], false);
        assert!(configure(&mut world, &json!({"rule":80})).is_err());
        assert_eq!(state(&world)["rule"], 2);
    }
}
