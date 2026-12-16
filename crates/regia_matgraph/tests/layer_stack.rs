// SPDX-License-Identifier: MPL-2.0
//! Core material layer stack composition tests (MAT-10, spec 80 § 14, ADR-14904).

use std::collections::BTreeMap;

use regia_matgraph::{
    ColorSpace, FunctionInput, FunctionSource, LayerComposeOptions, LayerPreviewMode, LayerReadError,
    MAX_MATERIAL_LAYERS, MaterialFunction, MaterialGraph, MaterialInstance, MaterialLayer, MaterialLayerSlot,
    MissingLayerPolicy, Node, ParamDecl, ParamValue, TextureDecl, ValueType, compile, compile_unvalidated,
    compose_layer_stack, compose_layer_stack_with_base_fallback, layer_to_standalone_graph,
    scoped_layer_param_name,
};

fn mem_reader(files: &BTreeMap<String, String>) -> impl FnMut(&str) -> Result<String, LayerReadError> + '_ {
    move |path: &str| {
        files
            .get(path)
            .cloned()
            .ok_or_else(|| LayerReadError::NotFound(path.to_string()))
    }
}

fn flat_layer(name: &str, rgb: [f32; 3]) -> MaterialLayer {
    let mut layer = MaterialLayer::new(name);
    layer.params.push(ParamDecl::new("tint", ParamValue::Color(rgb)));
    layer
        .nodes
        .insert("tint".to_string(), Node::Param("tint".to_string()));
    layer.nodes.insert("r".to_string(), Node::Float(0.5));
    layer.output.base_color = Some("tint".to_string());
    layer.output.roughness = Some("r".to_string());
    layer
}

fn up_normal_blend_fn() -> MaterialFunction {
    MaterialFunction {
        format_version: regia_matgraph::MATFUNC_FORMAT_VERSION,
        name: "up_facing".to_string(),
        category: "Blends".to_string(),
        description: "Mask 1 on up-facing normals".to_string(),
        expose_to_library: true,
        inputs: Vec::new(),
        nodes: BTreeMap::from([
            ("wn".to_string(), Node::WorldNormal),
            (
                "wy".to_string(),
                Node::Swizzle {
                    input: "wn".to_string(),
                    channels: "y".to_string(),
                },
            ),
            ("e0".to_string(), Node::Float(0.45)),
            ("e1".to_string(), Node::Float(0.55)),
            (
                "a".to_string(),
                Node::Smoothstep {
                    edge0: "e0".to_string(),
                    edge1: "e1".to_string(),
                    x: "wy".to_string(),
                },
            ),
        ]),
        outputs: BTreeMap::from([("alpha".to_string(), "a".to_string())]),
    }
}

#[test]
fn layer_stack_blends_two_layers_with_up_normal_blend_and_validates_wgsl() {
    let mut files = BTreeMap::new();
    files.insert(
        "red.matlayer.ron".to_string(),
        flat_layer("red", [0.9, 0.05, 0.05]).to_ron().expect("ron"),
    );
    files.insert(
        "blue.matlayer.ron".to_string(),
        flat_layer("blue", [0.05, 0.1, 0.9]).to_ron().expect("ron"),
    );
    files.insert(
        "up_blend.matfunc.ron".to_string(),
        up_normal_blend_fn().to_ron().expect("ron"),
    );

    let mut graph = MaterialGraph::new("cube_top_blue");
    graph
        .layers
        .push(MaterialLayerSlot::new("base", "red.matlayer.ron"));
    let mut top = MaterialLayerSlot::new("top", "blue.matlayer.ron");
    top.blend = Some("up_blend.matfunc.ron".to_string());
    graph.layers.push(top);

    let composed = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose");
    assert_eq!(composed.report.entry_count, 2);
    assert_eq!(composed.report.active_count, 2);
    assert!(composed.graph.layers.is_empty());

    // Full WGSL host validation (naga composition into forward/depth/shadow/velocity).
    let compiled = compile(&composed.graph).expect("full WGSL validate");
    assert!(compiled.wgsl.contains("mix("), "{}", compiled.wgsl);
    assert!(compiled.wgsl.contains("saturate("), "{}", compiled.wgsl);

    // Determinism: composing and compiling twice yields identical key and graph_hash.
    let composed2 = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose 2");
    let compiled2 = compile(&composed2.graph).expect("compile 2");
    assert_eq!(compiled.key, compiled2.key);
    assert_eq!(compiled.graph_hash, compiled2.graph_hash);
}

#[test]
fn layer_stack_hiding_upper_entry_skips_it_and_preserves_settings() {
    let mut files = BTreeMap::new();
    files.insert(
        "red.matlayer.ron".to_string(),
        flat_layer("red", [0.9, 0.05, 0.05]).to_ron().expect("ron"),
    );
    files.insert(
        "blue.matlayer.ron".to_string(),
        flat_layer("blue", [0.05, 0.1, 0.9]).to_ron().expect("ron"),
    );

    let mut graph = MaterialGraph::new("toggle");
    graph
        .layers
        .push(MaterialLayerSlot::new("base", "red.matlayer.ron"));
    let mut top = MaterialLayerSlot::new("top", "blue.matlayer.ron");
    top.weight = 0.6;
    top.param_overrides
        .insert("tint".to_string(), ParamValue::Color([0.2, 0.3, 0.95]));
    top.enabled = false;
    graph.layers.push(top);

    let hidden = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose hidden");
    assert_eq!(hidden.report.active_count, 1);
    assert_eq!(hidden.graph.params.len(), 1);
    assert_eq!(
        hidden.graph.params[0].name,
        scoped_layer_param_name("base", "tint")
    );
    let hidden_compiled = compile_unvalidated(&hidden.graph).expect("compile hidden");

    // Re-showing restores entry 1 with its saved weight and override intact.
    graph.layers[1].enabled = true;
    assert_eq!(graph.layers[1].weight, 0.6);
    assert_eq!(
        graph.layers[1].param_overrides.get("tint"),
        Some(&ParamValue::Color([0.2, 0.3, 0.95]))
    );
    let shown = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose shown");
    assert_eq!(shown.report.active_count, 2);
    assert_eq!(shown.graph.params.len(), 2);
    let shown_compiled = compile_unvalidated(&shown.graph).expect("compile shown");
    assert_ne!(hidden_compiled.key, shown_compiled.key);
}

#[test]
fn layer_stack_entry_without_blend_replaces_below_wholesale() {
    let mut base = flat_layer("base", [0.9, 0.05, 0.05]);
    base.nodes.insert("m".to_string(), Node::Float(1.0));
    base.output.metallic = Some("m".to_string());

    let top = flat_layer("top", [0.05, 0.1, 0.9]); // no metallic output wired

    let mut files = BTreeMap::new();
    files.insert("base.matlayer.ron".to_string(), base.to_ron().expect("ron"));
    files.insert("top.matlayer.ron".to_string(), top.to_ron().expect("ron"));

    let mut graph = MaterialGraph::new("replace");
    graph
        .layers
        .push(MaterialLayerSlot::new("base", "base.matlayer.ron"));
    // No blend, no mask_node, default weight 1.0 -> wholesale replace.
    graph
        .layers
        .push(MaterialLayerSlot::new("top", "top.matlayer.ron"));

    let composed = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose");
    // Unwired channel on replacing upper entry clears below's metallic channel back to default.
    assert!(composed.graph.output.metallic.is_none());
    let compiled = compile(&composed.graph).expect("compile");
    assert!(!compiled.wgsl.contains("mix("), "{}", compiled.wgsl);
    // Base color reads entry 1's parameter slot (slot 2), not entry 0's (slot 1).
    let top_slot = compiled
        .param(&scoped_layer_param_name("top", "tint"))
        .expect("top tint slot")
        .slot;
    let base_slot = compiled
        .param(&scoped_layer_param_name("base", "tint"))
        .expect("base tint slot")
        .slot;
    assert_ne!(top_slot, base_slot);
    assert!(
        compiled.wgsl.contains(&format!("material.graph[{top_slot}]")),
        "base_color should reference top tint slot {top_slot}: {}",
        compiled.wgsl
    );
    assert!(
        !compiled.wgsl.contains(&format!("material.graph[{base_slot}]")),
        "replaced base tint slot {base_slot} must not be read: {}",
        compiled.wgsl
    );
}

#[test]
fn layer_stack_same_asset_with_different_overrides_has_distinct_params_and_values() {
    let mut files = BTreeMap::new();
    files.insert(
        "paint.matlayer.ron".to_string(),
        flat_layer("paint", [0.5, 0.5, 0.5]).to_ron().expect("ron"),
    );

    let mut graph = MaterialGraph::new("two_coats");
    let mut coat_a = MaterialLayerSlot::new("coat_a", "paint.matlayer.ron");
    coat_a
        .param_overrides
        .insert("tint".to_string(), ParamValue::Color([0.9, 0.1, 0.1]));
    let mut coat_b = MaterialLayerSlot::new("coat_b", "paint.matlayer.ron");
    coat_b.weight = 0.5;
    coat_b
        .param_overrides
        .insert("tint".to_string(), ParamValue::Color([0.1, 0.2, 0.9]));
    graph.layers.push(coat_a);
    graph.layers.push(coat_b);

    let composed = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose");
    assert_eq!(composed.graph.params.len(), 2);
    assert_eq!(
        composed.graph.params[0].name,
        scoped_layer_param_name("coat_a", "tint")
    );
    assert_eq!(composed.graph.params[0].value, ParamValue::Color([0.9, 0.1, 0.1]));
    assert_eq!(
        composed.graph.params[1].name,
        scoped_layer_param_name("coat_b", "tint")
    );
    assert_eq!(composed.graph.params[1].value, ParamValue::Color([0.1, 0.2, 0.9]));
    compile(&composed.graph).expect("compiles cleanly");
}

#[test]
fn layer_stack_instance_param_override_keeps_same_shader_key_while_structural_edit_changes_key() {
    let mut files = BTreeMap::new();
    files.insert(
        "red.matlayer.ron".to_string(),
        flat_layer("red", [0.9, 0.05, 0.05]).to_ron().expect("ron"),
    );
    files.insert(
        "blue.matlayer.ron".to_string(),
        flat_layer("blue", [0.05, 0.1, 0.9]).to_ron().expect("ron"),
    );

    let mut graph = MaterialGraph::new("inst_test");
    graph
        .layers
        .push(MaterialLayerSlot::new("base", "red.matlayer.ron"));
    let composed_parent =
        compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
            .expect("compose parent");
    let compiled_parent = compile(&composed_parent.graph).expect("compile parent");

    // Instance overrides the base layer's scoped parameter -> validates and shares shader key.
    let mut inst = MaterialInstance::new("inst_test.matgraph.ron");
    let scoped = scoped_layer_param_name("base", "tint");
    inst.set(&scoped, ParamValue::Color([0.1, 0.8, 0.2]));
    inst.validate(&composed_parent.graph)
        .expect("instance validates against composed graph");
    let block = inst
        .param_block(&composed_parent.graph, 0.0)
        .expect("param block");
    assert_eq!(block[1], [0.1, 0.8, 0.2, 0.0]);

    // Modifying param_overrides on the slot keeps the exact same shader key.
    let mut param_edited = graph.clone();
    param_edited.layers[0]
        .param_overrides
        .insert("tint".to_string(), ParamValue::Color([0.1, 0.8, 0.2]));
    let composed_param = compose_layer_stack(
        &param_edited,
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("compose param edited");
    let compiled_param = compile(&composed_param.graph).expect("compile param edited");
    assert_eq!(compiled_parent.key, compiled_param.key);
    assert_eq!(compiled_parent.graph_hash, compiled_param.graph_hash);

    // Structural edit (adding entry 1) produces a new shader key.
    let mut structural = graph.clone();
    let mut top = MaterialLayerSlot::new("top", "blue.matlayer.ron");
    top.weight = 0.5;
    structural.layers.push(top);
    let composed_struct = compose_layer_stack(
        &structural,
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("compose structural");
    let compiled_struct = compile(&composed_struct.graph).expect("compile structural");
    assert_ne!(compiled_parent.key, compiled_struct.key);
}

#[test]
fn layer_stack_shared_input_affects_reader_and_leaves_ignorer_unchanged() {
    // Layer that reads shared `base_color` input and scales it by 0.5.
    let mut reader_layer = MaterialLayer::new("shared_reader");
    reader_layer
        .nodes
        .insert("in_col".to_string(), Node::Input("base_color".to_string()));
    reader_layer.nodes.insert("half".to_string(), Node::Float(0.5));
    reader_layer.nodes.insert(
        "scaled".to_string(),
        Node::Mul("in_col".to_string(), "half".to_string()),
    );
    reader_layer.output.base_color = Some("scaled".to_string());

    // Layer that ignores shared inputs completely.
    let ignorer_layer = flat_layer("ignorer", [0.3, 0.4, 0.5]);

    let mut files = BTreeMap::new();
    files.insert(
        "reader.matlayer.ron".to_string(),
        reader_layer.to_ron().expect("ron"),
    );
    files.insert(
        "ignorer.matlayer.ron".to_string(),
        ignorer_layer.to_ron().expect("ron"),
    );

    let make_graph = |layer_path: &str, shared_rgb: [f32; 3]| {
        let mut g = MaterialGraph::new("shared");
        g.nodes.insert("shared_col".to_string(), Node::Vec3(shared_rgb));
        g.output.base_color = Some("shared_col".to_string());
        g.layers.push(MaterialLayerSlot::new("base", layer_path));
        g
    };

    let reader_a = compose_layer_stack(
        &make_graph("reader.matlayer.ron", [1.0, 0.0, 0.0]),
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("reader a");
    let reader_b = compose_layer_stack(
        &make_graph("reader.matlayer.ron", [0.0, 0.0, 1.0]),
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("reader b");
    let comp_ra = compile(&reader_a.graph).expect("compile ra");
    let comp_rb = compile(&reader_b.graph).expect("compile rb");
    assert_ne!(
        comp_ra.key, comp_rb.key,
        "layer reading shared input must reflect shared input changes"
    );

    let ignorer_a = compose_layer_stack(
        &make_graph("ignorer.matlayer.ron", [1.0, 0.0, 0.0]),
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("ignorer a");
    let ignorer_b = compose_layer_stack(
        &make_graph("ignorer.matlayer.ron", [0.0, 0.0, 1.0]),
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("ignorer b");
    let comp_ia = compile(&ignorer_a.graph).expect("compile ia");
    let comp_ib = compile(&ignorer_b.graph).expect("compile ib");
    assert_eq!(
        comp_ia.key, comp_ib.key,
        "layer ignoring shared input must be unaffected by shared input changes"
    );
}

#[test]
fn layer_stack_solo_matches_standalone_and_mask_outputs_unlit_clamped_alpha() {
    let red = flat_layer("red", [0.9, 0.05, 0.05]);
    let blue = flat_layer("blue", [0.05, 0.1, 0.9]);
    let mut files = BTreeMap::new();
    files.insert("red.matlayer.ron".to_string(), red.to_ron().expect("ron"));
    files.insert("blue.matlayer.ron".to_string(), blue.to_ron().expect("ron"));

    let mut graph = MaterialGraph::new("preview_modes");
    graph.nodes.insert("over_mask".to_string(), Node::Float(1.75));
    graph
        .layers
        .push(MaterialLayerSlot::new("base", "red.matlayer.ron"));
    let mut top = MaterialLayerSlot::new("top", "blue.matlayer.ron");
    top.mask_node = Some("over_mask".to_string());
    graph.layers.push(top);

    // Solo entry 1 compiles cleanly and has the same emitted WGSL as standalone `blue`.
    let solo = compose_layer_stack(
        &graph,
        &mut mem_reader(&files),
        &LayerComposeOptions {
            preview: LayerPreviewMode::Solo(1),
            missing_policy: MissingLayerPolicy::Error,
        },
    )
    .expect("solo");
    let standalone = layer_to_standalone_graph(&blue);
    let comp_solo = compile(&solo.graph).expect("compile solo");
    let comp_standalone = compile(&standalone).expect("compile standalone");
    assert_eq!(comp_solo.wgsl, comp_standalone.wgsl);
    assert_eq!(comp_solo.key, comp_standalone.key);

    // Mask preview of entry 1 is unlit and saturates the alpha mask.
    let mask = compose_layer_stack(
        &graph,
        &mut mem_reader(&files),
        &LayerComposeOptions {
            preview: LayerPreviewMode::Mask(1),
            missing_policy: MissingLayerPolicy::Error,
        },
    )
    .expect("mask");
    assert!(mask.graph.shading.unlit);
    let comp_mask = compile(&mask.graph).expect("compile mask");
    assert!(comp_mask.wgsl.contains("saturate("), "{}", comp_mask.wgsl);
}

#[test]
fn layer_stack_caps_at_eight_and_reports_texture_binding_overflow_entry() {
    let mut files = BTreeMap::new();
    files.insert(
        "plain.matlayer.ron".to_string(),
        flat_layer("plain", [0.5, 0.5, 0.5]).to_ron().expect("ron"),
    );

    // 9 entries -> layer_limit error.
    let mut nine = MaterialGraph::new("nine");
    for i in 0..=MAX_MATERIAL_LAYERS {
        nine.layers
            .push(MaterialLayerSlot::new(format!("layer_{i}"), "plain.matlayer.ron"));
    }
    let errs = compose_layer_stack(&nine, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect_err("9 entries refused");
    assert!(errs.iter().any(|e| e.code == "layer_limit"), "{errs:?}");

    // Texture binding overflow (> GRAPH_TEXTURE_SLOTS = 7) names the crossing entry.
    let textured_layer = |name: &str, count: usize| {
        let mut l = MaterialLayer::new(name);
        l.nodes.insert("uv".to_string(), Node::TexCoord);
        for i in 0..count {
            let tname = format!("t{i}");
            l.textures.push(TextureDecl {
                name: tname.clone(),
                path: format!("tex_{name}_{i}.png"),
                color_space: ColorSpace::Srgb,
            });
            l.nodes.insert(
                format!("s{i}"),
                Node::Sample {
                    texture: tname,
                    uv: "uv".to_string(),
                    lod: None,
                },
            );
        }
        l.nodes.insert(
            "rgb".to_string(),
            Node::Swizzle {
                input: "s0".to_string(),
                channels: "rgb".to_string(),
            },
        );
        l.output.base_color = Some("rgb".to_string());
        l
    };
    files.insert(
        "four_tex.matlayer.ron".to_string(),
        textured_layer("four", 4).to_ron().expect("ron"),
    );

    let mut overflow = MaterialGraph::new("tex_overflow");
    overflow
        .layers
        .push(MaterialLayerSlot::new("base_four", "four_tex.matlayer.ron"));
    overflow
        .layers
        .push(MaterialLayerSlot::new("moss_crossing", "four_tex.matlayer.ron"));
    let errs = compose_layer_stack(
        &overflow,
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect_err("8 texture bindings exceeds 7");
    let tex_err = errs
        .iter()
        .find(|e| e.code == "layer_texture_limit")
        .expect("layer_texture_limit error");
    assert_eq!(tex_err.entry.as_deref(), Some("moss_crossing"));
    assert!(tex_err.message.contains("moss_crossing"), "{}", tex_err.message);
}

#[test]
fn layer_stack_blended_normals_are_renormalized_and_below_blend_inputs_work() {
    let mut base = flat_layer("base", [0.8, 0.2, 0.1]);
    base.nodes.insert("n".to_string(), Node::Vec3([0.1, 0.0, 0.995]));
    base.output.normal = Some("n".to_string());

    let mut top = flat_layer("top", [0.1, 0.2, 0.8]);
    top.nodes.insert("n".to_string(), Node::Vec3([-0.1, 0.0, 0.995]));
    top.output.normal = Some("n".to_string());

    // Blend function reading below_roughness to compute alpha.
    let blend = MaterialFunction {
        format_version: regia_matgraph::MATFUNC_FORMAT_VERSION,
        name: "rough_mask".to_string(),
        category: String::new(),
        description: String::new(),
        expose_to_library: false,
        inputs: vec![FunctionInput::new("below_roughness", ValueType::Float)],
        nodes: BTreeMap::from([
            ("r".to_string(), Node::Input("below_roughness".to_string())),
            ("a".to_string(), Node::Saturate("r".to_string())),
        ]),
        outputs: BTreeMap::from([("alpha".to_string(), "a".to_string())]),
    };

    let mut files = BTreeMap::new();
    files.insert("base.matlayer.ron".to_string(), base.to_ron().expect("ron"));
    files.insert("top.matlayer.ron".to_string(), top.to_ron().expect("ron"));

    let mut graph = MaterialGraph::new("normals");
    graph
        .functions
        .insert("rough_mask".to_string(), FunctionSource::Inline(blend));
    graph
        .layers
        .push(MaterialLayerSlot::new("base", "base.matlayer.ron"));
    let mut upper = MaterialLayerSlot::new("top", "top.matlayer.ron");
    upper.blend = Some("rough_mask".to_string());
    graph.layers.push(upper);

    let composed = compose_layer_stack(&graph, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect("compose");
    let compiled = compile(&composed.graph).expect("compile");
    assert!(
        compiled.wgsl.contains("normalize("),
        "blended normal must be renormalized: {}",
        compiled.wgsl
    );
}

#[test]
fn layer_stack_missing_output_errors_with_base_fallback_and_missing_upper_warns() {
    let mut files = BTreeMap::new();
    files.insert(
        "red.matlayer.ron".to_string(),
        flat_layer("red", [0.9, 0.1, 0.1]).to_ron().expect("ron"),
    );
    let empty_layer = MaterialLayer::new("empty");
    files.insert(
        "empty.matlayer.ron".to_string(),
        empty_layer.to_ron().expect("ron"),
    );

    // Upper layer with no outputs fails strict compose, falls back to base layer in preview.
    let mut broken = MaterialGraph::new("broken_upper");
    broken
        .layers
        .push(MaterialLayerSlot::new("base", "red.matlayer.ron"));
    broken
        .layers
        .push(MaterialLayerSlot::new("broken", "empty.matlayer.ron"));
    let errs = compose_layer_stack(&broken, &mut mem_reader(&files), &LayerComposeOptions::default())
        .expect_err("empty output layer refused");
    assert_eq!(errs[0].code, "layer_empty_output");
    assert_eq!(errs[0].asset.as_deref(), Some("empty.matlayer.ron"));

    let (fallback, reported) = compose_layer_stack_with_base_fallback(
        &broken,
        &mut mem_reader(&files),
        &LayerComposeOptions::default(),
    )
    .expect("falls back to base layer");
    assert_eq!(reported.len(), 1);
    assert_eq!(fallback.report.active_count, 1);
    compile(&fallback.graph).expect("base fallback compiles");

    // Missing upper file skipped with warning under SkipUpperWithWarning.
    let mut deleted = MaterialGraph::new("deleted_upper");
    deleted
        .layers
        .push(MaterialLayerSlot::new("base", "red.matlayer.ron"));
    deleted
        .layers
        .push(MaterialLayerSlot::new("gone", "deleted.matlayer.ron"));
    let lenient = compose_layer_stack(
        &deleted,
        &mut mem_reader(&files),
        &LayerComposeOptions {
            preview: LayerPreviewMode::Full,
            missing_policy: MissingLayerPolicy::SkipUpperWithWarning,
        },
    )
    .expect("missing upper skipped");
    assert_eq!(lenient.report.active_count, 1);
    assert!(lenient.report.entries[1].missing);
    assert_eq!(lenient.report.warnings.len(), 1);
    assert!(lenient.report.warnings[0].contains("deleted.matlayer.ron"));
}
