// SPDX-License-Identifier: MPL-2.0
//! Agent tests for named effect inputs: listing, placed undo coalescing, runtime writes that
//! stay off the undo stack, and promote / rename / delete as one undo step each.

use std::path::PathBuf;

use regia_vfx::format::SpawnMode;
use serde_json::{Value, json};

use super::agent::methods;
use super::*;
use crate::viewport_agent::Handler;

const REL: &str = "vfx/fountain.vfx.ron";

fn method(name: &str) -> Handler {
    methods()
        .into_iter()
        .find(|(schema, _)| schema.name == name)
        .map(|(_, handler)| handler)
        .expect("registered")
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    method(name)(world, &params)
}

fn project() -> (World, PathBuf) {
    let text = template("fountain").to_ron().expect("template");
    let root = regia_test_utils::unique_temp_dir("vfx-inputs");
    let file = root.join(REL);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    let tmp = file.with_extension("ron.tmp");
    std::fs::write(&tmp, &text).expect("write");
    std::fs::rename(&tmp, &file).expect("rename");
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject { root: Some(root) });
    world.insert_resource(UndoStack::new());
    (world, file)
}

fn open(world: &mut World) {
    call(world, "editor.vfx_open", json!({ "path": REL })).expect("open");
}

fn depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

fn listed(world: &mut World) -> Value {
    call(world, "editor.vfx_inputs", json!({})).expect("inputs")
}

#[test]
fn editor_vfx_inputs_lists_declared_inputs() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
    let doc = call(&mut world, "editor.vfx_inputs", json!({ "name": "rate" })).expect("list");
    assert_eq!(doc["inputs"].as_array().expect("inputs").len(), 1);
    assert_eq!(doc["inputs"][0]["name"], "rate");
    assert_eq!(doc["inputs"][0]["kind"], "float");
    assert_eq!(doc["inputs"][0]["stage"], "spawn");
    assert_eq!(doc["inputs"][0]["bindings"][0]["target"], "spawn.rate");
    assert!((doc["inputs"][0]["resolved"].as_f64().expect("resolved") - 20.0).abs() < 1e-6);
    let missing = call(&mut world, "editor.vfx_inputs", json!({ "name": "missing" })).expect_err("unknown");
    let reason = missing
        .data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);
    assert_eq!(reason, Some("vfx_editor_unknown_input"));
}

#[test]
fn editor_vfx_input_set_placed_is_one_undo() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
    let after_promote = depth(&world);
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "placed", "value": 5.0 }),
    )
    .expect("placed 5");
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "placed", "value": 8.0 }),
    )
    .expect("placed 8");
    assert_eq!(
        depth(&world),
        after_promote + 1,
        "two writes of one input coalesce"
    );
    let doc = listed(&mut world);
    assert!((doc["inputs"][0]["resolved"].as_f64().expect("resolved") - 8.0).abs() < 1e-6);
    assert!(undo(&mut world), "undo placed");
    assert_eq!(depth(&world), after_promote);
    let doc = listed(&mut world);
    assert!(doc["inputs"][0]["placed"].is_null());
    assert!((doc["inputs"][0]["resolved"].as_f64().expect("resolved") - 20.0).abs() < 1e-6);
    call(
        &mut world,
        "editor.vfx_input_clear",
        json!({ "name": "rate", "layer": "placed" }),
    )
    .expect("clear empty placed");
    assert_eq!(
        depth(&world),
        after_promote,
        "clearing an absent override is not an undo step"
    );
}

#[test]
fn editor_vfx_input_set_runtime_is_not_undo() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
    let after_promote = depth(&world);
    let doc = call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "runtime", "value": 4.0 }),
    )
    .expect("runtime");
    assert_eq!(depth(&world), after_promote);
    assert_eq!(doc["undo_depth"], after_promote);
    assert!((doc["inputs"][0]["resolved"].as_f64().expect("resolved") - 4.0).abs() < 1e-6);
    assert!(undo(&mut world), "undo promote");
    let doc = listed(&mut world);
    assert!(doc["inputs"].as_array().expect("inputs").is_empty());
}

#[test]
fn editor_vfx_edit_promote_rename_delete_are_one_undo_each() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
    assert_eq!(depth(&world), 1);
    {
        let def = def_of(&world);
        assert_eq!(def.system.parameters[0].name, "rate");
        assert_eq!(def.system.param_bindings[0].param, "rate");
        assert_eq!(def.system.param_bindings[0].target, "spawn.rate");
    }
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "rename_input", "name": "rate", "value": "gain" }),
    )
    .expect("rename");
    assert_eq!(depth(&world), 2);
    {
        let def = def_of(&world);
        assert_eq!(def.system.parameters[0].name, "gain");
        assert_eq!(def.system.param_bindings[0].param, "gain");
    }
    assert!(undo(&mut world), "undo rename");
    assert_eq!(def_of(&world).system.parameters[0].name, "rate");
    assert_eq!(depth(&world), 1);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "delete_input", "name": "rate" }),
    )
    .expect("delete");
    assert_eq!(depth(&world), 2);
    {
        let def = def_of(&world);
        assert!(def.system.parameters.is_empty());
        assert!(def.system.param_bindings.is_empty());
        assert!(matches!(def.emitters[0].spawn.mode, SpawnMode::Rate(rate) if (rate - 20.0).abs() < 1e-6));
    }
    assert!(undo(&mut world), "undo delete");
    assert_eq!(def_of(&world).system.parameters[0].name, "rate");
    assert_eq!(def_of(&world).system.param_bindings[0].target, "spawn.rate");
}

fn mark_clean(world: &mut World) {
    world
        .get_resource_mut::<UndoStack>()
        .expect("undo stack")
        .mark_saved();
}

fn dirty(world: &World) -> bool {
    world.get_resource::<UndoStack>().expect("undo stack").is_dirty()
}

/// A placed write is saved state: it marks the level dirty, one save clears that, and undo
/// below the clean point dirties again. A repeat of the same value is not a step. A runtime
/// write stays off the stack.
#[test]
fn editor_vfx_input_set_placed_dirties_once_per_save() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
    mark_clean(&mut world);
    assert!(!dirty(&world));
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "placed", "value": 5.0 }),
    )
    .expect("placed");
    assert!(
        dirty(&world),
        "a placed write that changes the saved map marks the level dirty"
    );
    let copy = world
        .get_resource::<regia_scene::effect_inputs::LevelEffectInputs>()
        .and_then(|level| level.editor_copy(REL).cloned())
        .expect("editor copy");
    assert!((copy.overrides.applied[0].number - 5.0).abs() < 1e-6);
    let mut scene = regia_scene::format::SceneFile::new();
    super::input_agent::keep_saved_effect_inputs(&world, &mut scene);
    let text = scene.to_ron_string().expect("save");
    let reloaded = regia_scene::format::SceneFile::from_ron_str(&text).expect("reload");
    let stored = regia_scene::effect_inputs::LevelEffectInputs::from_scene(&reloaded)
        .expect("present")
        .expect("parses");
    assert!((stored.editor_copy(REL).expect("copy").overrides.applied[0].number - 5.0).abs() < 1e-6);
    mark_clean(&mut world);
    assert!(!dirty(&world), "one mark_saved is the undo-clean point");
    assert!(undo(&mut world), "undo placed");
    assert!(dirty(&world), "undo below the clean point dirties the level");
    assert!(
        world
            .get_resource::<regia_scene::effect_inputs::LevelEffectInputs>()
            .is_none_or(|level| level.editor_copy(REL).is_none()),
        "undo removes the saved copy"
    );
    assert!(redo(&mut world), "redo placed");
    assert!(!dirty(&world), "redo back to the clean point is clean");
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "placed", "value": 5.0 }),
    )
    .expect("same value");
    assert_eq!(
        depth(&world),
        2,
        "a write that does not change the map is not a step"
    );
    assert!(!dirty(&world));
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "runtime", "value": 4.0 }),
    )
    .expect("runtime");
    assert!(!dirty(&world), "a runtime write is not saved state");
    assert_eq!(depth(&world), 2);
}

/// Reopening the effect restores the placed value from the level, after the asset file holds
/// the input the override names.
#[test]
fn editor_vfx_input_placed_reloads_on_reopen() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
    call(&mut world, "editor.vfx_edit", json!({ "op": "save" })).expect("save asset");
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "placed", "value": 6.0 }),
    )
    .expect("placed");
    open(&mut world);
    let doc = listed(&mut world);
    assert!((doc["inputs"][0]["resolved"].as_f64().expect("resolved") - 6.0).abs() < 1e-6);
    assert!((doc["inputs"][0]["placed"].as_f64().expect("placed") - 6.0).abs() < 1e-6);
}

fn fnv64_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn def_of(world: &World) -> regia_vfx::format::VfxSystemDef {
    world
        .get_resource::<VfxEditorPanel>()
        .and_then(VfxEditorPanel::doc)
        .map(|doc| doc.state.def.clone())
        .expect("open")
}

const PANEL_SIZE: [f32; 2] = [1400.0, 3600.0];

fn promote_rate(world: &mut World) {
    call(
        world,
        "editor.vfx_edit",
        json!({ "op": "promote_input", "emitter": "main", "param": "spawn.rate", "name": "rate" }),
    )
    .expect("promote");
}

fn draw_panel(
    ctx: &egui::Context,
    world: &mut World,
    events: Vec<egui::Event>,
) -> egui::accesskit::TreeUpdate {
    crate::canvas_keys::test_input::frame(ctx, PANEL_SIZE, events, |ui| {
        super::panel::vfx_editor_panel_no_gpu(ui, world);
    })
}

fn draw_panel_twice(ui: &mut egui::Ui, world: &mut World) {
    if ui.ctx().current_pass_index() == 0 {
        ui.ctx().request_discard("test: second pass of the effect inputs");
    }
    super::panel::vfx_editor_panel_no_gpu(ui, world);
}

/// Whether a screen reader would speak `name` for some node. egui keeps a label's text in
/// the node's value and a control's accessible name in its label (`spoken_name`).
fn has_label(update: &egui::accesskit::TreeUpdate, name: &str) -> bool {
    update
        .nodes
        .iter()
        .any(|(_, node)| crate::a11y_bridge::spoken_name(update, node) == name)
}

fn label_disabled(update: &egui::accesskit::TreeUpdate, name: &str) -> bool {
    update
        .nodes
        .iter()
        .any(|(_, node)| crate::a11y_bridge::spoken_name(update, node) == name && node.is_disabled())
}

fn press(ctx: &egui::Context, world: &mut World, key: egui::Key) -> egui::accesskit::TreeUpdate {
    draw_panel(
        ctx,
        world,
        vec![crate::canvas_keys::test_input::key(key, egui::Modifiers::NONE)],
    )
}

fn tab(ctx: &egui::Context, world: &mut World, name: &str, back: bool) {
    crate::canvas_keys::test_input::tab_to(ctx, PANEL_SIZE, name, back, 800, |ui| {
        super::panel::vfx_editor_panel_no_gpu(ui, world);
    });
}

/// The inspector and the preview strip are keyboard controls. A placed override is one undo
/// step and coalesces by name. The preview strip writes the runtime layer and is not a step.
/// A runtime value disables the placed number. Resetting the preview clears that layer only.
#[test]
fn inspector_and_preview_strip_edit_inputs_from_the_keyboard() {
    for scale in [1.0, 1.5] {
        let (mut world, _) = project();
        open(&mut world);
        promote_rate(&mut world);
        let after_promote = depth(&world);
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(scale);
        ctx.all_styles_mut(|style| style.animation_time = 0.0);
        let first = draw_panel(&ctx, &mut world, vec![]);
        for name in [
            "Effect inputs",
            "Preview inputs",
            "Override rate",
            "Placed rate",
            "Reset rate",
            "Reset all overrides",
            "Reset preview inputs",
            "Preview rate",
            "Applies to new particles",
        ] {
            assert!(has_label(&first, name), "scale {scale} missing `{name}`");
        }
        tab(&ctx, &mut world, "Override rate", false);
        press(&ctx, &mut world, egui::Key::Space);
        assert_eq!(
            depth(&world),
            after_promote + 1,
            "scale {scale}: override is one step"
        );
        tab(&ctx, &mut world, "Placed rate", false);
        press(&ctx, &mut world, egui::Key::ArrowUp);
        assert_eq!(
            depth(&world),
            after_promote + 1,
            "scale {scale}: a second write of the same input coalesces"
        );
        let doc = listed(&mut world);
        let placed = doc["inputs"][0]["placed"].as_f64().expect("placed");
        assert!((placed - 21.0).abs() < 1e-3, "scale {scale}: placed {placed}");
        assert!(doc["inputs"][0]["runtime"].is_null());
        tab(&ctx, &mut world, "Preview rate", true);
        press(&ctx, &mut world, egui::Key::ArrowUp);
        assert_eq!(
            depth(&world),
            after_promote + 1,
            "scale {scale}: preview is not undo"
        );
        let doc = listed(&mut world);
        let runtime = doc["inputs"][0]["runtime"].as_f64().expect("runtime");
        assert!((runtime - 22.0).abs() < 1e-3, "scale {scale}: runtime {runtime}");
        let locked = draw_panel(&ctx, &mut world, vec![]);
        assert!(
            label_disabled(&locked, "Placed rate"),
            "scale {scale}: a runtime value locks the placed number"
        );
        assert!(has_label(&locked, "Runtime value"), "scale {scale}");
        tab(&ctx, &mut world, "Reset preview inputs", false);
        press(&ctx, &mut world, egui::Key::Space);
        assert_eq!(
            depth(&world),
            after_promote + 1,
            "scale {scale}: reset preview is not undo"
        );
        let doc = listed(&mut world);
        assert!(
            doc["inputs"][0]["runtime"].is_null(),
            "scale {scale}: runtime cleared"
        );
        assert!((doc["inputs"][0]["placed"].as_f64().expect("placed") - 21.0).abs() < 1e-3);
        tab(&ctx, &mut world, "Reset all overrides", false);
        press(&ctx, &mut world, egui::Key::Space);
        assert_eq!(
            depth(&world),
            after_promote + 2,
            "scale {scale}: reset all is its own step"
        );
        let doc = listed(&mut world);
        assert!(
            doc["inputs"][0]["placed"].is_null(),
            "scale {scale}: placed cleared"
        );
    }
}

/// An override whose input was deleted stays visible and can be removed. That removal is one
/// undo step.
#[test]
fn orphan_row_offers_remove() {
    let (mut world, _) = project();
    open(&mut world);
    promote_rate(&mut world);
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "placed", "value": 5.0 }),
    )
    .expect("placed");
    call(
        &mut world,
        "editor.vfx_edit",
        json!({ "op": "delete_input", "name": "rate" }),
    )
    .expect("delete");
    let before = depth(&world);
    let ctx = egui::Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let drawn = draw_panel(&ctx, &mut world, vec![]);
    assert!(has_label(&drawn, "Remove override rate"));
    assert!(has_label(&drawn, "Override rate no longer matches an input"));
    tab(&ctx, &mut world, "Remove override rate", false);
    press(&ctx, &mut world, egui::Key::Space);
    assert_eq!(depth(&world), before + 1, "removing a placed orphan is one step");
    let doc = listed(&mut world);
    assert!(doc["orphans"].as_array().expect("orphans").is_empty());
}

/// A curve input shows its key count. Turning Override on stores the whole default curve.
#[test]
fn curve_row_shows_key_count_and_overrides_the_whole_curve() {
    let (mut world, _) = project();
    open(&mut world);
    call(
        &mut world,
        "editor.vfx_edit",
        json!({
            "op": "promote_input",
            "emitter": "main",
            "param": "update.size_over_life",
            "name": "size"
        }),
    )
    .expect("promote");
    let before = depth(&world);
    let ctx = egui::Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let drawn = draw_panel(&ctx, &mut world, vec![]);
    assert!(has_label(&drawn, "Curve, 0 keys"));
    assert!(has_label(&drawn, "Applies to every live particle"));
    tab(&ctx, &mut world, "Override size", false);
    press(&ctx, &mut world, egui::Key::Space);
    assert_eq!(depth(&world), before + 1);
    let doc = listed(&mut world);
    assert_eq!(doc["inputs"][0]["kind"], "curve");
    assert_eq!(doc["inputs"][0]["placed"], json!([]));
}

/// The pipeline identity ignores a driven rate and changes when the render mode does.
#[test]
fn pipeline_key_ignores_a_driven_rate_and_changes_with_render_mode() {
    use regia_vfx::format::RenderMode;
    let (mut world, _) = project();
    open(&mut world);
    promote_rate(&mut world);
    let base = def_of(&world);
    let key = super::preview::pipeline_key(&base);
    let stamp = super::preview::effect_stamp(&base);
    let serialized = base.to_ron().expect("serialize");
    assert_eq!(
        stamp,
        fnv64_bytes(serialized.as_bytes()),
        "the stamp hashes the serialized document, including its trailing newline"
    );
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "runtime", "value": 4.0 }),
    )
    .expect("runtime");
    let panel = world.get_resource::<VfxEditorPanel>().expect("panel");
    let driven = super::panel::preview_definition(panel, &base);
    assert_eq!(super::preview::pipeline_key(&driven), key);
    assert_ne!(super::preview::effect_stamp(&driven), stamp);
    match driven.emitters[0].spawn.mode {
        SpawnMode::Rate(rate) => assert!((rate - 4.0).abs() < 1e-4, "driven rate {rate}"),
        other => panic!("rate became {other:?}"),
    }
    let mut structural = base.clone();
    structural.emitters[0].render.mode = RenderMode::Mesh;
    assert_ne!(super::preview::pipeline_key(&structural), key);
    let mut numbers = base.clone();
    match &mut numbers.emitters[0].spawn.mode {
        SpawnMode::Rate(rate) => *rate = 4.0,
        other => panic!("rate became {other:?}"),
    }
    numbers.emitters[0]
        .update
        .size_over_life
        .push(regia_vfx::format::FloatKey { t: 0.5, v: 2.0 });
    numbers.emitters[0].init.color.push(regia_vfx::format::ColorKey {
        t: 0.0,
        color: "#ff0000".to_owned(),
    });
    assert_eq!(
        super::preview::pipeline_key(&numbers),
        key,
        "a driven number, color or curve does not change the pipeline"
    );
    assert_ne!(super::preview::effect_stamp(&numbers), stamp);
    let mut shape = base.clone();
    shape.emitters[0].init.shape = regia_vfx::format::ShapeDef::Sphere {
        radius: regia_vfx::format::RangeDef { min: 0.5, max: 0.5 },
        surface: false,
    };
    assert_ne!(super::preview::pipeline_key(&shape), key, "emission shape");
    let mut mesh = base.clone();
    mesh.emitters[0].render.mesh = Some("props/shard.mesh".to_owned());
    assert_ne!(super::preview::pipeline_key(&mesh), key, "render mesh");
    let mut blend = base.clone();
    blend.emitters[0].render.blend = regia_vfx::format::BlendMode::Alpha;
    assert_ne!(super::preview::pipeline_key(&blend), key, "blend");
    let mut sprite = base.clone();
    sprite.emitters[0].render.sprite = regia_vfx::format::SpriteId::Spark;
    assert_ne!(super::preview::pipeline_key(&sprite), key, "sprite");
}

/// egui may draw the panel twice in one frame. The key event is on the first pass, and the
/// second pass sees that same click. Applying it on both passes clears the override the click
/// just set, and steps a dragged value twice.
#[test]
fn a_discarded_pass_applies_each_input_edit_once() {
    let (mut world, _) = project();
    open(&mut world);
    promote_rate(&mut world);
    let after_promote = depth(&world);
    let ctx = egui::Context::default();
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    crate::canvas_keys::test_input::tab_to(&ctx, PANEL_SIZE, "Override rate", false, 800, |ui| {
        draw_panel_twice(ui, &mut world)
    });
    crate::canvas_keys::test_input::frame(
        &ctx,
        PANEL_SIZE,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::Space,
            egui::Modifiers::NONE,
        )],
        |ui| draw_panel_twice(ui, &mut world),
    );
    assert_eq!(depth(&world), after_promote + 1, "override is one step");
    crate::canvas_keys::test_input::tab_to(&ctx, PANEL_SIZE, "Placed rate", false, 800, |ui| {
        draw_panel_twice(ui, &mut world);
    });
    crate::canvas_keys::test_input::frame(
        &ctx,
        PANEL_SIZE,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::ArrowUp,
            egui::Modifiers::NONE,
        )],
        |ui| draw_panel_twice(ui, &mut world),
    );
    assert_eq!(depth(&world), after_promote + 1, "the second write coalesces");
    let doc = listed(&mut world);
    let placed = doc["inputs"][0]["placed"].as_f64().expect("placed");
    assert!((placed - 21.0).abs() < 1e-3, "placed {placed}");
    crate::canvas_keys::test_input::tab_to(&ctx, PANEL_SIZE, "Preview rate", true, 800, |ui| {
        draw_panel_twice(ui, &mut world);
    });
    crate::canvas_keys::test_input::frame(
        &ctx,
        PANEL_SIZE,
        vec![crate::canvas_keys::test_input::key(
            egui::Key::ArrowUp,
            egui::Modifiers::NONE,
        )],
        |ui| draw_panel_twice(ui, &mut world),
    );
    assert_eq!(depth(&world), after_promote + 1, "preview is not undo");
    let doc = listed(&mut world);
    let runtime = doc["inputs"][0]["runtime"].as_f64().expect("runtime");
    assert!((runtime - 22.0).abs() < 1e-3, "runtime {runtime}");
}

/// A later step, then a driven-rate retarget, create no pipelines beyond the first frame.
/// Skips when this process has no headless device.
#[test]
fn a_driven_rate_does_not_create_a_pipeline() {
    let device = match crate::render::headless_device() {
        Ok(device) => device,
        Err(error) => {
            eprintln!("skipping the pipeline-cache check: no headless GPU ({error})");
            return;
        }
    };
    let (mut world, _) = project();
    open(&mut world);
    promote_rate(&mut world);
    let created = regia_render::pipeline_cache::pipelines_created_on_this_thread;
    render_preview(&mut world, &device, 0.2);
    let after_first = created();
    render_preview(&mut world, &device, 0.4);
    let after_step = created();
    assert_eq!(
        after_step, after_first,
        "a later step of the same effect creates no pipeline"
    );
    call(
        &mut world,
        "editor.vfx_input_set",
        json!({ "name": "rate", "layer": "runtime", "value": 4.0 }),
    )
    .expect("runtime");
    render_preview(&mut world, &device, 0.2);
    let after_change = created();
    assert_eq!(
        after_change.saturating_sub(after_step),
        after_step.saturating_sub(after_first),
        "a driven rate creates no pipeline"
    );
}

fn render_preview(world: &mut World, device: &regia_render::RenderDevice, time: f32) {
    let (driven, meshes, revision) = {
        let panel = world.get_resource::<VfxEditorPanel>().expect("panel");
        let base = panel.doc().expect("doc").state.def.clone();
        (
            super::panel::preview_definition(panel, &base),
            panel.meshes.clone(),
            panel.doc().expect("doc").revision,
        )
    };
    let mut panel = world.get_resource_mut::<VfxEditorPanel>().expect("panel");
    super::preview::render_with_meshes(
        &mut panel.preview,
        device,
        &driven,
        &super::preview::PreviewRequest {
            revision,
            seed: 1,
            time,
            width: 64,
            height: 64,
        },
        &meshes,
    )
    .expect("preview frame");
}
