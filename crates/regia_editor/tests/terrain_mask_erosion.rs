// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for WLD-06 (terrain region mask) and WLD-07 (thermal and hydraulic erosion
//! brushes).

use regia_agent::extension::AgentExtension;
use regia_agent::protocol::RpcError;
use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_editor::command::UndoStack;
use regia_editor::terrain_tool::{TerrainTool, begin_stroke, continue_stroke, end_stroke, pump};
use regia_terrain::{CdlodConfig, LayerWeightMap, Terrain, TerrainLayers, TerrainMap, TerrainPaint};
use serde_json::{Value, json};

fn edit_world_with_ridge() -> (World, Entity) {
    let mut world = World::new();
    world.init_resource::<UndoStack>();
    world.init_resource::<TerrainTool>();
    regia_editor::agent_ext::install(&mut world);

    // 65x65 terrain, 64 m wide (1 m per sample), centered at origin:
    // a steep ridge along X = 0 (col 32) sloping sharply down to both sides.
    let n = 65u32;
    let mut heights = Vec::with_capacity((n * n) as usize);
    for r in 0..n {
        for c in 0..n {
            let dx = (c as f32 - 32.0).abs();
            let dz = (r as f32 - 32.0) * 0.15;
            let ridge = (14.0 - dx * 1.4).max(0.0);
            let hill = 10.0 + ridge + (dz.sin() * 1.5);
            heights.push(hill);
        }
    }
    let map = TerrainMap::from_heights(n, n, heights, 64.0, 100.0, 0.0).expect("valid terrain map");
    let terrain = Terrain::new(
        &map.to_heightfield(),
        64.0,
        100.0,
        0.0,
        CdlodConfig::default(),
        4,
        TerrainLayers::default(),
    )
    .expect("terrain");
    let paint = TerrainPaint(LayerWeightMap::new(n, n, 2).expect("paint"));
    let entity = world.spawn((terrain, paint)).id();
    (world, entity)
}

fn call_editor(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let ext = world.resource::<AgentExtension>().clone();
    let (_, handler) = ext
        .method(method)
        .unwrap_or_else(|| panic!("editor method `{method}` is not registered"));
    handler(world, &params)
}

fn height_bits(world: &World, entity: Entity) -> Vec<u32> {
    world
        .get::<Terrain>(entity)
        .expect("terrain")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect()
}

fn layer_bytes(world: &World, entity: Entity, layer: u32) -> Vec<u8> {
    world
        .get::<TerrainPaint>(entity)
        .expect("paint")
        .0
        .plane(layer)
        .expect("plane")
        .to_vec()
}

fn undo(world: &mut World) -> bool {
    world.resource_scope::<UndoStack, bool>(|w, mut s| s.undo(w))
}

fn redo(world: &mut World) -> bool {
    world.resource_scope::<UndoStack, bool>(|w, mut s| s.redo(w))
}

/// WLD-06: painting a terrain region mask limits later sculpt and paint strokes so samples outside
/// the mask are untouched bit-for-bit; subtracting, show/hide, invert and clear work; mask edits
/// are undoable and agent-settable.
#[test]
fn wld06_terrain_region_mask_limits_strokes_is_undoable_and_agent_settable() {
    let (mut world, entity) = edit_world_with_ridge();

    // 1. Paint a region mask on the left half via agent (`editor.terrain_mask`).
    let painted = call_editor(
        &mut world,
        "editor.terrain_mask",
        json!({
            "op": "paint",
            "center": [-10.0, 0.0],
            "radius": 6.0,
            "hardness": 1.0,
            "strength": 1.0,
        }),
    )
    .expect("paint mask");
    assert_eq!(painted["active"], true);
    let masked_after_paint = painted["masked_samples"].as_u64().expect("count");
    assert!(masked_after_paint > 50, "painted mask covers samples: {painted}");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);

    // 2. Subtract a smaller circle inside the mask (same as Shift-drag).
    let subtracted = call_editor(
        &mut world,
        "editor.terrain_mask",
        json!({
            "op": "subtract",
            "center": [-10.0, 0.0],
            "radius": 2.0,
            "hardness": 1.0,
            "strength": 1.0,
        }),
    )
    .expect("subtract mask");
    let masked_after_sub = subtracted["masked_samples"].as_u64().expect("count");
    assert!(
        masked_after_sub < masked_after_paint,
        "subtract shrank the mask: {masked_after_sub} vs {masked_after_paint}"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 2);

    // 3. Sculpt height stroke spanning both masked and unmasked regions.
    let before_heights = height_bits(&world, entity);
    call_editor(
        &mut world,
        "editor.terrain_brush_set",
        json!({ "mode": "raise", "size": 16.0, "strength": 4.0, "falloff": 1.0 }),
    )
    .expect("set raise brush");
    assert!(begin_stroke(&mut world, entity, Vec2::new(-10.0, 0.0), false));
    end_stroke(&mut world);
    pump(&mut world, true);
    let after_heights = height_bits(&world, entity);

    let map = &world.get::<Terrain>(entity).expect("terrain").map;
    let width = map.width() as usize;
    let sample_idx = |x: f32, z: f32| -> usize {
        let [c, r] = map.world_to_grid(x, z);
        r.round() as usize * width + c.round() as usize
    };
    let inside_idx = sample_idx(-14.0, 0.0); // inside painted mask, outside subtracted hole
    let hole_idx = sample_idx(-10.0, 0.0); // subtracted hole -> must stay untouched
    let outside_idx = sample_idx(2.0, 0.0); // inside 16 m brush, outside mask -> untouched
    assert_ne!(
        after_heights[inside_idx], before_heights[inside_idx],
        "masked sample must be sculpted"
    );
    assert_eq!(
        after_heights[hole_idx], before_heights[hole_idx],
        "subtracted mask hole must remain untouched"
    );
    assert_eq!(
        after_heights[outside_idx], before_heights[outside_idx],
        "unmasked sample under the brush must remain untouched"
    );

    // 4. Material layer paint stroke also respects the mask.
    let before_weights = layer_bytes(&world, entity, 1);
    world.resource_mut::<TerrainTool>().select_mode(5);
    world.resource_mut::<TerrainTool>().step_layer(1);
    call_editor(
        &mut world,
        "editor.terrain_brush_set",
        json!({ "size": 16.0, "strength": 1.0, "falloff": 1.0 }),
    )
    .expect("set paint brush");
    assert!(begin_stroke(&mut world, entity, Vec2::new(-10.0, 0.0), false));
    end_stroke(&mut world);
    pump(&mut world, true);
    let after_weights = layer_bytes(&world, entity, 1);
    assert!(
        after_weights[inside_idx] > before_weights[inside_idx],
        "masked sample must receive layer paint"
    );
    assert_eq!(
        after_weights[hole_idx], before_weights[hole_idx],
        "subtracted mask hole must remain unpainted"
    );
    assert_eq!(
        after_weights[outside_idx], before_weights[outside_idx],
        "unmasked sample must remain unpainted"
    );

    // 5. Show/hide is view state: toggles visibility and stays off the undo stack.
    let depth_before_view = world.resource::<UndoStack>().undo_depth();
    let hidden = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "hide" })).expect("hide");
    assert_eq!(hidden["visible"], false);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth_before_view);
    let shown = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "show" })).expect("show");
    assert_eq!(shown["visible"], true);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth_before_view);

    // 6. Invert is undoable and flips which side sculpt strokes touch.
    let inverted = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "invert" })).expect("invert");
    assert_eq!(inverted["active"], true);
    assert_eq!(world.resource::<UndoStack>().undo_depth(), depth_before_view + 1);
    let before_inv_sculpt = height_bits(&world, entity);
    call_editor(
        &mut world,
        "editor.terrain_brush_set",
        json!({ "mode": "raise", "size": 16.0, "strength": 3.0, "falloff": 1.0 }),
    )
    .expect("raise");
    assert!(begin_stroke(&mut world, entity, Vec2::new(-10.0, 0.0), false));
    end_stroke(&mut world);
    pump(&mut world, true);
    let after_inv_sculpt = height_bits(&world, entity);
    assert_eq!(
        after_inv_sculpt[inside_idx], before_inv_sculpt[inside_idx],
        "inverted mask protects previously masked sample"
    );
    assert_ne!(
        after_inv_sculpt[outside_idx], before_inv_sculpt[outside_idx],
        "inverted mask allows sculpting outside the original region"
    );

    // Undo sculpt + undo invert restores the exact pre-invert masked count.
    assert!(undo(&mut world));
    assert!(undo(&mut world));
    let restored = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "state" })).expect("state");
    assert_eq!(restored["masked_samples"], json!(masked_after_sub));

    // 7. Clear is undoable and lets strokes edit freely again.
    let cleared = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "clear" })).expect("clear");
    assert_eq!(cleared["active"], false);
    assert_eq!(cleared["masked_samples"], json!(0));
    assert!(undo(&mut world));
    let restored_clear =
        call_editor(&mut world, "editor.terrain_mask", json!({ "op": "state" })).expect("state");
    assert_eq!(restored_clear["active"], true);
    assert_eq!(restored_clear["masked_samples"], json!(masked_after_sub));
    assert!(redo(&mut world));
    let recleared = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "state" })).expect("state");
    assert_eq!(recleared["active"], false);

    // 8. Viewport mask paint drag and Shift-subtract drag each record one undo step.
    let depth_before_drag = world.resource::<UndoStack>().undo_depth();
    world.resource_mut::<TerrainTool>().select_mask_mode();
    call_editor(
        &mut world,
        "editor.terrain_brush_set",
        json!({ "size": 5.0, "strength": 1.0, "falloff": 1.0 }),
    )
    .expect("mask brush");
    assert!(begin_stroke(&mut world, entity, Vec2::new(8.0, -2.0), false));
    continue_stroke(&mut world, Vec2::new(8.0, 2.0));
    end_stroke(&mut world);
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth_before_drag + 1,
        "viewport mask paint drag is one undo step"
    );
    let after_vp_paint = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "state" }))
        .expect("state")["masked_samples"]
        .as_u64()
        .expect("count");
    assert!(after_vp_paint > 20);
    // Shift subtracts in viewport mask mode.
    assert!(begin_stroke(&mut world, entity, Vec2::new(8.0, 0.0), true));
    end_stroke(&mut world);
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        depth_before_drag + 2,
        "viewport Shift-subtract drag is one undo step"
    );
    let after_vp_sub = call_editor(&mut world, "editor.terrain_mask", json!({ "op": "state" }))
        .expect("state")["masked_samples"]
        .as_u64()
        .expect("count");
    assert!(after_vp_sub < after_vp_paint);
}

/// WLD-07: thermal (slope talus) and hydraulic (rain/sediment) erosion exist as terrain sculpt
/// brush modes, run in the brush thread, expose strength and iteration settings, and record one
/// undo step per stroke.
#[test]
fn wld07_terrain_erosion_brushes_run_in_brush_thread_and_undo_in_one_step() {
    let (mut world, entity) = edit_world_with_ridge();

    // --- Thermal erosion ---
    let thermal_cfg = call_editor(
        &mut world,
        "editor.terrain_brush_set",
        json!({
            "mode": "thermal_erosion",
            "size": 10.0,
            "strength": 0.9,
            "falloff": 0.5,
            "talus": 0.1,
            "iterations": 12,
        }),
    )
    .expect("configure thermal erosion");
    assert_eq!(thermal_cfg["mode"], "thermal_erosion");
    assert!(
        (thermal_cfg["talus"].as_f64().expect("talus") - 0.1).abs() < 1e-6,
        "talus: {thermal_cfg}"
    );
    assert_eq!(thermal_cfg["iterations"], json!(12));

    let before_thermal = height_bits(&world, entity);
    let crest_before = world
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .sample_bilinear(0.0, 0.0);
    let far_before = world
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .sample_bilinear(26.0, 26.0);

    // Drag along the ridge in the background brush thread.
    assert!(begin_stroke(&mut world, entity, Vec2::new(0.0, -4.0), false));
    continue_stroke(&mut world, Vec2::new(0.0, 4.0));
    end_stroke(&mut world);
    pump(&mut world, true);

    let after_thermal = height_bits(&world, entity);
    let crest_after = world
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .sample_bilinear(0.0, 0.0);
    let far_after = world
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .sample_bilinear(26.0, 26.0);
    assert_ne!(after_thermal, before_thermal, "thermal erosion changed heights");
    assert!(
        crest_after < crest_before,
        "thermal erosion lowered the steep ridge crest: {crest_before} -> {crest_after}"
    );
    assert_eq!(
        far_after.to_bits(),
        far_before.to_bits(),
        "samples outside the brush remain untouched"
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        1,
        "thermal erosion drag is one undo step"
    );
    assert!(undo(&mut world));
    assert_eq!(
        height_bits(&world, entity),
        before_thermal,
        "undo restores pre-thermal heights bit for bit"
    );
    assert!(redo(&mut world));
    assert_eq!(
        height_bits(&world, entity),
        after_thermal,
        "redo restores thermal erosion bit for bit"
    );

    // --- Hydraulic erosion ---
    let hydraulic_cfg = call_editor(
        &mut world,
        "editor.terrain_brush_set",
        json!({
            "mode": "hydraulic_erosion",
            "size": 10.0,
            "strength": 0.9,
            "falloff": 0.5,
            "iterations": 10,
            "rain": 1.5,
            "sediment": 1.5,
        }),
    )
    .expect("configure hydraulic erosion");
    assert_eq!(hydraulic_cfg["mode"], "hydraulic_erosion");
    assert_eq!(hydraulic_cfg["iterations"], json!(10));
    assert!(
        (hydraulic_cfg["rain"].as_f64().expect("rain") - 1.5).abs() < 1e-6,
        "rain: {hydraulic_cfg}"
    );
    assert!(
        (hydraulic_cfg["sediment"].as_f64().expect("sediment") - 1.5).abs() < 1e-6,
        "sediment: {hydraulic_cfg}"
    );

    let before_hydraulic = height_bits(&world, entity);
    assert!(begin_stroke(&mut world, entity, Vec2::new(0.0, -4.0), false));
    continue_stroke(&mut world, Vec2::new(0.0, 4.0));
    end_stroke(&mut world);
    pump(&mut world, true);

    let after_hydraulic = height_bits(&world, entity);
    assert_ne!(
        after_hydraulic, before_hydraulic,
        "hydraulic erosion changed heights"
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        2,
        "hydraulic erosion drag is one undo step"
    );
    assert!(undo(&mut world));
    assert_eq!(
        height_bits(&world, entity),
        before_hydraulic,
        "undo restores pre-hydraulic heights bit for bit"
    );
    assert!(redo(&mut world));
    assert_eq!(
        height_bits(&world, entity),
        after_hydraulic,
        "redo restores hydraulic erosion bit for bit"
    );
}
