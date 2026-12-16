// SPDX-License-Identifier: MPL-2.0
use std::path::Path;

use regia_asset::{
    AlphaMode, AnisotropyParams, AssetId, ClearcoatParams, CullMode, HardSurfaceParams, MaterialAssetRon,
    TextureSlot, TransmissionParams,
};
use regia_ecs::prelude::World;
use regia_matgraph::{ColorSpace, GraphAlphaMode, MaterialGraph, ParamValue};
use regia_render::LabMaterial;
use serde_json::json;

use super::*;

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn hosted_world(dir: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    world.insert_resource(crate::command::UndoStack::new());
    world
}

/// A preset with every factor away from its default and the shading blocks the graph carries.
fn factors_material() -> MaterialAssetRon {
    let mut m = MaterialAssetRon::default_standard();
    m.name = Some("brass".into());
    m.base.base_color = [0.8, 0.35, 0.2, 1.0];
    m.base.metallic = 0.6;
    m.base.roughness = 0.35;
    m.base.emissive = [0.05, 0.1, 0.02];
    m.base.emissive_strength = 2.0;
    m.clearcoat = Some(ClearcoatParams {
        factor: 0.5,
        roughness: 0.2,
        normal_map: None,
    });
    m.anisotropy = Some(AnisotropyParams {
        strength: 0.4,
        direction: [0.0, 1.0],
    });
    m.hard_surface = Some(HardSurfaceParams::default());
    m
}

fn param<'a>(graph: &'a MaterialGraph, name: &str) -> &'a ParamValue {
    &graph
        .params
        .iter()
        .find(|p| p.name == name)
        .unwrap_or_else(|| panic!("param {name}"))
        .value
}

/// MAT-16: the factors become graph parameters with the source's values, the maps become
/// texture samples in the right color spaces wired to the right outputs, the graph compiles,
/// and the material the renderer builds from it has the source's shading factors (the ones
/// `LabMaterial::from_authored` sets from the preset).
#[test]
fn converted_graph_carries_the_preset_and_compiles() {
    let source = factors_material();
    let conversion = graph_from_material(&source, "brass");
    let graph = &conversion.graph;
    assert!(conversion.lost.is_empty(), "{:?}", conversion.lost);
    assert_eq!(graph.name, "brass");
    assert_eq!(param(graph, "base_color"), &ParamValue::Color([0.8, 0.35, 0.2]));
    assert_eq!(param(graph, "opacity"), &ParamValue::Float(1.0));
    assert_eq!(param(graph, "metallic"), &ParamValue::Float(0.6));
    assert_eq!(param(graph, "roughness"), &ParamValue::Float(0.35));
    assert_eq!(param(graph, "emissive"), &ParamValue::Color([0.05, 0.1, 0.02]));
    assert_eq!(param(graph, "emissive_strength"), &ParamValue::Float(2.0));
    assert!(graph.output.base_color.is_some() && graph.output.emissive.is_some());
    assert!(graph.output.alpha.is_none(), "an opaque source writes no opacity");
    regia_matgraph::compile(graph).expect("the converted graph compiles");

    let from_graph =
        crate::matgraph_editor::preview::graph_lab_material(graph, None, None).expect("graph material");
    let from_source = LabMaterial::from_authored(&source);
    assert_eq!(from_graph.alpha_mode, from_source.alpha_mode);
    let (g, s) = (&from_graph.hard_surface, &from_source.hard_surface);
    assert!(
        (g.clearcoat - s.clearcoat).abs() < 1e-6,
        "{} {}",
        g.clearcoat,
        s.clearcoat
    );
    assert!((g.clearcoat_roughness - s.clearcoat_roughness).abs() < 1e-6);
    assert!((g.anisotropy - s.anisotropy).abs() < 1e-6);
    assert!((g.anisotropy_rotation - s.anisotropy_rotation).abs() < 1e-6);
    assert_eq!(g.multi_scatter, s.multi_scatter);
    assert_eq!(g.specular_occlusion, s.specular_occlusion);

    // Without a hard-surface block the source runs without either compensation; so does the graph.
    let mut plain = factors_material();
    plain.hard_surface = None;
    let graph = graph_from_material(&plain, "plain").graph;
    assert!(!graph.shading.multi_scatter && !graph.shading.specular_occlusion);
    assert_eq!(
        LabMaterial::from_authored(&plain).hard_surface.multi_scatter,
        0.0,
        "the reference the graph matches"
    );

    // Maps: color maps sRGB, data maps linear, paths project-relative under assets/.
    let mut mapped = factors_material();
    mapped.base.base_color_map = Some(TextureSlot::Path("textures/brass_albedo.png".into()));
    mapped.base.normal_map = Some(TextureSlot::Path("assets/textures/brass_n.png".into()));
    mapped.base.orm_map = Some(TextureSlot::Path("textures/brass_orm.png".into()));
    mapped.base.emissive_map = Some(TextureSlot::Path("textures/brass_e.png".into()));
    mapped.render_state.alpha_mode = AlphaMode::Mask;
    mapped.render_state.alpha_cutoff = 0.4;
    let conversion = graph_from_material(&mapped, "mapped");
    assert!(conversion.lost.is_empty(), "{:?}", conversion.lost);
    let graph = &conversion.graph;
    let texture = |name: &str| {
        graph
            .textures
            .iter()
            .find(|t| t.name == name)
            .map(|t| (t.path.as_str(), t.color_space))
    };
    assert_eq!(
        texture("base_color_map"),
        Some(("assets/textures/brass_albedo.png", ColorSpace::Srgb))
    );
    assert_eq!(
        texture("normal_map"),
        Some(("assets/textures/brass_n.png", ColorSpace::Linear))
    );
    assert_eq!(
        texture("orm_map"),
        Some(("assets/textures/brass_orm.png", ColorSpace::Linear))
    );
    assert_eq!(
        texture("emissive_map"),
        Some(("assets/textures/brass_e.png", ColorSpace::Srgb))
    );
    assert!(graph.output.normal.is_some() && graph.output.occlusion.is_some());
    assert!(graph.output.alpha.is_some(), "a masked source writes opacity");
    assert_eq!(graph.shading.alpha_mode, GraphAlphaMode::Mask(0.4));
    regia_matgraph::compile(graph).expect("the mapped graph compiles");
}

/// MAT-16: what the graph cannot carry is listed, and the rest still converts.
#[test]
fn lossy_parts_of_the_preset_are_listed() {
    let mut source = factors_material();
    source.transmission = Some(TransmissionParams {
        factor: 0.5,
        ..TransmissionParams::default()
    });
    source.base.ior = 1.33;
    source.base.normal_map = Some(TextureSlot::Asset(AssetId::default()));
    source.base.orm_map = Some(TextureSlot::Path("../outside.png".into()));
    source.render_state.cull_mode = Some(CullMode::None);
    let conversion = graph_from_material(&source, "lossy");
    let keys: Vec<&str> = conversion.lost.iter().map(|l| l.key.as_str()).collect();
    for key in [
        "transmission",
        "ior",
        "texture_asset:normal_map",
        "texture_path:orm_map",
        "double_sided",
    ] {
        assert!(keys.contains(&key), "{key} missing from {keys:?}");
    }
    assert!(
        conversion.graph.textures.is_empty(),
        "no map the graph cannot name"
    );
    regia_matgraph::compile(&conversion.graph).expect("the rest still compiles");
}

/// MAT-16 command: `editor.material_convert_to_graph` writes `<stem>.matgraph.ron` beside the
/// source, opens it in the material graph editor, refuses to replace it unless asked, refuses a
/// non-material source, and puts nothing on the undo stack (it creates a file; it edits no open
/// document).
#[test]
fn convert_command_writes_opens_and_refuses_overwrite() {
    let dir = regia_test_utils::unique_temp_dir("material-convert-cmd");
    let materials = dir.join("assets/materials");
    std::fs::create_dir_all(&materials).expect("dir");
    let text = factors_material().to_ron_string().expect("ron");
    std::fs::write(materials.join("brass.material.ron"), text).expect("write");
    let mut world = hosted_world(&dir);
    let method = methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.material_convert_to_graph")
        .map(|(_, handler)| handler)
        .expect("registered");

    let answer = method(
        &mut world,
        &json!({ "path": "assets/materials/brass.material.ron" }),
    )
    .expect("converts");
    assert_eq!(answer["path"], "assets/materials/brass.matgraph.ron");
    assert_eq!(answer["exact"], true);
    assert_eq!(answer["opened"], true);
    let written = std::fs::read_to_string(materials.join("brass.matgraph.ron")).expect("written");
    let graph = MaterialGraph::from_ron(&written).expect("parses");
    assert_eq!(graph.name, "brass");
    assert_eq!(param(&graph, "base_color"), &ParamValue::Color([0.8, 0.35, 0.2]));
    regia_matgraph::compile(&graph).expect("the written graph compiles");
    let editor = world.resource::<crate::matgraph_editor::MatGraphEditor>();
    assert_eq!(
        editor.path.as_deref(),
        Some(materials.join("brass.matgraph.ron").as_path()),
        "the graph editor has the new file open"
    );
    assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);

    let again = method(
        &mut world,
        &json!({ "path": "assets/materials/brass.material.ron" }),
    )
    .expect_err("exists");
    assert_eq!(
        again.data.as_ref().map(|d| d["code"].clone()),
        Some(json!("material_convert_exists"))
    );
    method(
        &mut world,
        &json!({ "path": "assets/materials/brass.material.ron", "overwrite": true }),
    )
    .expect("overwrite");
    let other = method(
        &mut world,
        &json!({ "path": "assets/materials/brass.material.ron", "target": "assets/graphs/brass2.matgraph.ron" }),
    )
    .expect("another target");
    assert_eq!(other["path"], "assets/graphs/brass2.matgraph.ron");
    assert!(dir.join("assets/graphs/brass2.matgraph.ron").is_file());
    let not_material = method(
        &mut world,
        &json!({ "path": "assets/materials/brass.matgraph.ron" }),
    )
    .expect_err("not a preset");
    assert_eq!(
        not_material.data.as_ref().map(|d| d["code"].clone()),
        Some(json!("material_convert_not_material"))
    );
    let bad_target = method(
        &mut world,
        &json!({ "path": "assets/materials/brass.material.ron", "target": "assets/materials/x.png" }),
    )
    .expect_err("bad target");
    assert_eq!(
        bad_target.data.as_ref().map(|d| d["code"].clone()),
        Some(json!("material_convert_bad_target"))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Mean and largest per-channel difference over two same-size images.
fn image_diff(a: &egui::ColorImage, b: &egui::ColorImage) -> (f64, u8) {
    assert_eq!(a.size, b.size);
    let mut sum = 0u64;
    let mut max = 0u8;
    for (pa, pb) in a.pixels.iter().zip(&b.pixels) {
        for (ca, cb) in [(pa.r(), pb.r()), (pa.g(), pb.g()), (pa.b(), pb.b())] {
            let d = ca.abs_diff(cb);
            sum += u64::from(d);
            max = max.max(d);
        }
    }
    (sum as f64 / (a.pixels.len() * 3) as f64, max)
}

/// MAT-16 done-when: the converted graph's preview matches the source's. Both render the
/// preview sphere on the same renderer: the source as the runtime builds it
/// (`LabMaterial::from_authored`), the graph through the graph editor's preview path. Skips
/// without an adapter. A control (the source with another base color) shows the comparison
/// can fail.
#[test]
fn converted_graph_preview_matches_source_preview() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match crate::render::headless_device() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("skip converted_graph_preview_matches_source_preview: {err}");
            return;
        }
    };
    let size = [96.0, 96.0];
    for (label, source) in [
        ("factors", factors_material()),
        ("plain", {
            let mut m = factors_material();
            m.hard_surface = None;
            m.clearcoat = None;
            m.anisotropy = None;
            m
        }),
    ] {
        let reference = crate::material_editor::render_sphere_preview(
            &device,
            &LabMaterial::from_authored(&source),
            size,
            0,
        )
        .expect("source renders");
        let graph = graph_from_material(&source, label).graph;
        let converted =
            crate::matgraph_editor::preview::render_graph_preview(&device, &graph, None, None, size)
                .expect("graph renders");
        let (mean, max) = image_diff(&reference, &converted);
        assert!(mean < 1.0 && max <= 6, "{label}: mean {mean:.3} max {max}");

        let mut other = source.clone();
        other.base.base_color = [0.2, 0.5, 0.8, 1.0];
        let control = crate::material_editor::render_sphere_preview(
            &device,
            &LabMaterial::from_authored(&other),
            size,
            0,
        )
        .expect("control renders");
        let (mean, _) = image_diff(&control, &converted);
        assert!(mean > 4.0, "{label}: the control differs (mean {mean:.3})");
    }
}

#[test]
fn conversion_reports_inheritance_and_render_state_losses() {
    let mut source = factors_material();
    source.parent = Some(AssetId::default());
    source.render_state.cull_mode = Some(CullMode::Front);
    source.render_state.depth_write = Some(false);
    source.render_state.queue_offset = 3;
    let conversion = graph_from_material(&source, "overrides");
    for key in ["parent", "cull_front", "depth_write", "queue_offset"] {
        assert!(
            conversion.lost.iter().any(|part| part.key == key),
            "missing {key}"
        );
    }
    regia_matgraph::compile(&conversion.graph).expect("local factors still compile");
}

#[test]
fn conversion_refuses_paths_outside_the_project_without_writing() {
    let dir = regia_test_utils::unique_temp_dir("material-convert-paths");
    let source = dir.join("assets/brass.material.ron");
    crate::atomic_write::write_atomic(
        &source,
        factors_material().to_ron_string().expect("ron").as_bytes(),
    )
    .expect("source");
    let mut world = hosted_world(&dir);
    for params in [
        json!({"path": "../brass.material.ron"}),
        json!({"path": "assets/brass.material.ron", "target": "../brass.matgraph.ron"}),
        json!({"path": "assets/brass.material.ron", "target": "assets/bad.png"}),
        json!({"path": "assets/brass.material.ron", "overwrite": "yes"}),
    ] {
        convert_method(&mut world, &params).expect_err("invalid conversion rejected");
    }
    assert!(!dir.join("assets/brass.matgraph.ron").exists());
    assert!(!world.contains_resource::<crate::matgraph_editor::MatGraphEditor>());
    assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn converted_textured_graph_preview_matches_source_preview() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = match crate::render::headless_device() {
        Ok(device) => device,
        Err(err) => {
            eprintln!("skip converted_textured_graph_preview_matches_source_preview: {err}");
            return;
        }
    };
    let dir = regia_test_utils::unique_temp_dir("material-convert-maps");
    let textures = dir.join("assets/textures");
    std::fs::create_dir_all(&textures).expect("textures");
    for (name, rgba) in [
        ("albedo", [180, 110, 75, 220]),
        ("normal", [140, 120, 250, 255]),
        ("orm", [200, 150, 100, 255]),
        ("emissive", [90, 120, 150, 255]),
    ] {
        image::RgbaImage::from_pixel(4, 4, image::Rgba(rgba))
            .save(textures.join(format!("{name}.png")))
            .expect("texture");
    }
    for (label, alpha, packed) in [
        ("opaque-packed", AlphaMode::Opaque, true),
        ("mask-unpacked", AlphaMode::Mask, false),
        ("blend-packed", AlphaMode::Blend, true),
    ] {
        let mut source = factors_material();
        source.base.base_color_map = Some(TextureSlot::Path("textures/albedo.png".into()));
        source.base.normal_map = Some(TextureSlot::Path("textures/normal.png".into()));
        source.base.orm_map = Some(TextureSlot::Path("textures/orm.png".into()));
        source.base.emissive_map = Some(TextureSlot::Path("textures/emissive.png".into()));
        source.base.orm_packed = packed;
        source.render_state.alpha_mode = alpha;
        let path = dir.join("assets/source.material.ron");
        crate::atomic_write::write_atomic(&path, source.to_ron_string().expect("ron").as_bytes())
            .expect("source");
        let material = crate::mesh_source::load_material_file(Some(&dir), &path).expect("source maps");
        let reference = crate::material_editor::render_sphere_preview(&device, &material, [96.0, 96.0], 0)
            .expect("source renders");
        let graph = graph_from_material(&source, label).graph;
        let converted = crate::matgraph_editor::preview::render_graph_preview(
            &device,
            &graph,
            Some(&dir.join("assets")),
            Some(&dir),
            [96.0, 96.0],
        )
        .expect("graph maps render");
        let (mean, max) = image_diff(&reference, &converted);
        eprintln!("{label}: mean {mean:.3}, max {max}");
        assert!(mean < 1.0 && max <= 6, "{label}: mean {mean:.3} max {max}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn opaque_conversion_preserves_authored_coverage() {
    let mut source = factors_material();
    source.base.base_color[3] = 0.4;
    let graph = graph_from_material(&source, "opaque-coverage").graph;
    assert_eq!(graph.shading.alpha_mode, GraphAlphaMode::Opaque);
    assert_eq!(param(&graph, "opacity"), &ParamValue::Float(0.4));
    assert_eq!(graph.output.alpha.as_deref(), Some("opacity_out"));
    source.base.base_color[3] = 1.0;
    source.base.base_color_map = Some(TextureSlot::Path("textures/color.png".into()));
    let graph = graph_from_material(&source, "opaque-map").graph;
    assert_eq!(graph.shading.alpha_mode, GraphAlphaMode::Opaque);
    assert_eq!(graph.output.alpha.as_deref(), Some("opacity_out"));
}
