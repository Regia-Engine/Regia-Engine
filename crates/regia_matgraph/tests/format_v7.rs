// SPDX-License-Identifier: MPL-2.0
//! Tests for `.matgraph.ron` v7, `.matfunc.ron` v6, `.matparams.ron` v1, and `.matlayer.ron` v1
//! (ADR-14432: MAT-07, MAT-10, MAT-11, MAT-14).

use std::collections::BTreeMap;

use regia_matgraph::{
    FunctionInput, FunctionSource, MATFUNC_FORMAT_VERSION, MATGRAPH_FORMAT_VERSION, MATLAYER_FORMAT_VERSION,
    MATPARAMS_FORMAT_VERSION, MaterialFunction, MaterialGraph, MaterialLayer, MaterialLayerSlot,
    MaterialParamSet, Node, ParamValue, SharedParamDecl, ValueType, compile_unvalidated,
};

#[test]
fn matgraph_v7_shared_params_layers_named_reroutes_and_function_metadata() {
    // v8 (ADR-16099) adds only the optional `domain`; the v7 fields below are unchanged.
    assert_eq!(MATGRAPH_FORMAT_VERSION, 8);
    assert_eq!(MATFUNC_FORMAT_VERSION, 6);
    assert_eq!(MATPARAMS_FORMAT_VERSION, 1);
    assert_eq!(MATLAYER_FORMAT_VERSION, 1);

    let mut graph = MaterialGraph::new("layered_rock");
    graph.shared_param_sets.insert(
        "weather".to_string(),
        "assets/materials/weather.matparams.ron".to_string(),
    );
    let mut slot = MaterialLayerSlot::new("moss", "assets/materials/moss.matlayer.ron");
    slot.mask_node = Some("wet".to_string());
    slot.weight = 0.75;
    slot.param_overrides
        .insert("roughness".to_string(), ParamValue::Float(0.8));
    graph.layers.push(slot);

    let func = MaterialFunction {
        format_version: MATFUNC_FORMAT_VERSION,
        name: "scale_tint".to_string(),
        category: "Color/Adjust".to_string(),
        description: "Multiplies an RGB color by an optional gain".to_string(),
        expose_to_library: true,
        inputs: vec![
            FunctionInput::new("color", ValueType::Vec3),
            FunctionInput {
                name: "gain".to_string(),
                ty: ValueType::Float,
                optional: true,
                default: Some(ParamValue::Float(0.5)),
            },
        ],
        nodes: BTreeMap::from([
            ("c".to_string(), Node::Input("color".to_string())),
            ("g".to_string(), Node::Input("gain".to_string())),
            ("out".to_string(), Node::Mul("c".to_string(), "g".to_string())),
        ]),
        outputs: BTreeMap::from([("out".to_string(), "out".to_string())]),
    };
    graph
        .functions
        .insert("scale_tint".to_string(), FunctionSource::Inline(func.clone()));

    graph.nodes.insert(
        "wet".to_string(),
        Node::SharedParam {
            set: "weather".to_string(),
            name: "wetness".to_string(),
            ty: ValueType::Float,
        },
    );
    graph
        .nodes
        .insert("base".to_string(), Node::Vec3([0.4, 0.35, 0.3]));
    graph.nodes.insert(
        "decl_base".to_string(),
        Node::NamedRerouteDecl {
            name: "albedo".to_string(),
            input: "base".to_string(),
        },
    );
    graph.nodes.insert(
        "use_base".to_string(),
        Node::NamedRerouteUse("albedo".to_string()),
    );
    graph.nodes.insert(
        "tinted".to_string(),
        Node::Call {
            function: "scale_tint".to_string(),
            args: BTreeMap::from([("color".to_string(), "use_base".to_string())]),
            output: Some("out".to_string()),
        },
    );
    graph.output.base_color = Some("tinted".to_string());
    graph.output.roughness = Some("wet".to_string());

    let ron = graph.to_ron().expect("serialize v7 graph");
    let parsed = MaterialGraph::from_ron(&ron).expect("parse v7 graph");
    assert_eq!(parsed, graph);

    // Named reroutes, SharedParam, and optional function inputs with defaults all compile.
    let compiled = compile_unvalidated(&parsed).expect("v7 graph compiles");
    assert!(compiled.wgsl.contains("fn material_surface"));

    // Standalone .matfunc.ron v6 round-trip.
    let func_ron = func.to_ron().expect("serialize v6 func");
    let func_parsed = MaterialFunction::from_ron(&func_ron).expect("parse v6 func");
    assert_eq!(func_parsed, func);
    assert!(func_parsed.expose_to_library);
    assert_eq!(func_parsed.category, "Color/Adjust");
    assert!(func_parsed.inputs[1].optional);

    // Standalone .matparams.ron v1 and .matlayer.ron v1 round-trip.
    let mut set = MaterialParamSet::new("weather");
    set.params
        .push(SharedParamDecl::new("wetness", ParamValue::Float(0.3)));
    let set_ron = set.to_ron().expect("serialize matparams");
    assert_eq!(
        MaterialParamSet::from_ron(&set_ron).expect("parse matparams"),
        set
    );

    let mut layer = MaterialLayer::new("moss");
    layer.category = "Foliage".to_string();
    layer
        .nodes
        .insert("green".to_string(), Node::Vec3([0.1, 0.35, 0.1]));
    layer.output.base_color = Some("green".to_string());
    let layer_ron = layer.to_ron().expect("serialize matlayer");
    assert_eq!(
        MaterialLayer::from_ron(&layer_ron).expect("parse matlayer"),
        layer
    );
}

/// Two named reroutes with one name in the same node map, or a reroute with no name, are
/// refused: which declaration a reader would bind to cannot depend on node-name order.
#[test]
fn duplicate_or_empty_named_reroutes_are_refused() {
    let mut graph = MaterialGraph::new("reroutes");
    graph.nodes.insert("a".to_string(), Node::Vec3([1.0, 0.0, 0.0]));
    graph.nodes.insert("b".to_string(), Node::Vec3([0.0, 1.0, 0.0]));
    let decl = |input: &str| Node::NamedRerouteDecl {
        name: "albedo".to_string(),
        input: input.to_string(),
    };
    graph.nodes.insert("decl_a".to_string(), decl("a"));
    graph.nodes.insert("decl_b".to_string(), decl("b"));
    graph
        .nodes
        .insert("use".to_string(), Node::NamedRerouteUse("albedo".to_string()));
    graph.output.base_color = Some("use".to_string());
    let errors = compile_unvalidated(&graph).expect_err("duplicate reroute name");
    assert!(errors.to_string().contains("declared more than once"), "{errors}");

    graph.nodes.remove("decl_b");
    compile_unvalidated(&graph).expect("one declaration compiles");

    graph.nodes.insert(
        "decl_empty".to_string(),
        Node::NamedRerouteDecl {
            name: String::new(),
            input: "b".to_string(),
        },
    );
    let errors = compile_unvalidated(&graph).expect_err("empty reroute name");
    assert!(errors.to_string().contains("non-empty name"), "{errors}");
}

/// An optional function input's default stands in for the argument, so a default of another
/// type than the input declares is refused like a mistyped argument.
#[test]
fn an_optional_input_default_must_match_the_input_type() {
    let function = |default: ParamValue| MaterialFunction {
        format_version: MATFUNC_FORMAT_VERSION,
        name: "tint".to_string(),
        category: String::new(),
        description: String::new(),
        expose_to_library: false,
        inputs: vec![FunctionInput {
            name: "color".to_string(),
            ty: ValueType::Vec3,
            optional: true,
            default: Some(default),
        }],
        nodes: BTreeMap::from([("c".to_string(), Node::Input("color".to_string()))]),
        outputs: BTreeMap::from([("out".to_string(), "c".to_string())]),
    };
    let graph_with = |default: ParamValue| {
        let mut graph = MaterialGraph::new("defaults");
        graph
            .functions
            .insert("tint".to_string(), FunctionSource::Inline(function(default)));
        graph.nodes.insert(
            "call".to_string(),
            Node::Call {
                function: "tint".to_string(),
                args: BTreeMap::new(),
                output: None,
            },
        );
        graph.output.base_color = Some("call".to_string());
        graph
    };
    compile_unvalidated(&graph_with(ParamValue::Vec3([0.5, 0.5, 0.5]))).expect("a Vec3 default");
    let errors = compile_unvalidated(&graph_with(ParamValue::Float(0.5))).expect_err("a Float default");
    assert!(errors.to_string().contains("the function takes Vec3"), "{errors}");
}

/// A layer slot's weight is a blend factor in `0..=1` and its overrides are finite; the loader
/// refuses a slot with no layer path, a weight outside `0..=1` or NaN, or a NaN override.
#[test]
fn the_loader_refuses_invalid_layer_slots() {
    let with_slot = |slot: MaterialLayerSlot| {
        let mut graph = MaterialGraph::new("layered");
        graph.layers.push(slot);
        graph.to_ron().expect("serialize")
    };
    let good = MaterialLayerSlot::new("moss", "assets/materials/moss.matlayer.ron");
    MaterialGraph::from_ron(&with_slot(good.clone())).expect("a valid slot loads");

    let mut heavy = good.clone();
    heavy.weight = 1.5;
    let mut nan_weight = good.clone();
    nan_weight.weight = f32::NAN;
    let mut no_path = good.clone();
    no_path.layer = String::new();
    let mut nan_override = good;
    nan_override
        .param_overrides
        .insert("roughness".to_string(), ParamValue::Float(f32::NAN));
    for (what, slot) in [
        ("weight above 1", heavy),
        ("NaN weight", nan_weight),
        ("no layer path", no_path),
        ("NaN override", nan_override),
    ] {
        let err = MaterialGraph::from_ron(&with_slot(slot)).expect_err(what);
        assert!(err.to_string().contains("layer `moss`"), "{what}: {err}");
    }
}
