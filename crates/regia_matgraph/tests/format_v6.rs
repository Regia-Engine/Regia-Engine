// SPDX-License-Identifier: MPL-2.0
//! Format batch 3, `.matgraph.ron` 5 → 6 and `.matfunc.ron` 4 → 5 (ADR-10203 (5b, 5c), ADR-10496):
//! static switches per render tier (`SwitchDecl::tiers`, KI-ED-072) and Code nodes with several
//! outputs (`Node::Code::outputs`, KI-ED-075). Old files load with the new fields at their
//! defaults and resave at the new versions; a newer version word is refused; a tier picks its
//! switch value; a two-output Code node typechecks both outputs. Fixed inputs, no GPU.

use std::collections::BTreeMap;

use regia_matgraph::compile::{compile_unvalidated_with_tier, compile_with_tier};
use regia_matgraph::format::CodeOutput;
use regia_matgraph::{
    CodeInput, FormatError, FunctionSource, MATFUNC_FORMAT_VERSION, MATGRAPH_FORMAT_VERSION,
    MaterialFunction, MaterialGraph, Node, SwitchDecl, ValueType, compile, compile_lenient,
    compile_unvalidated,
};

/// A v5 graph using everything v6 extends: a static switch and a single-output Code node.
const V5_GRAPH: &str = r#"(
    format_version: 5,
    switches: [(name: "detail", default: false)],
    nodes: {
        "uv": TexCoord,
        "u": Swizzle(input: "uv", channels: "x"),
        "red": Vec3((1.0, 0.0, 0.0)),
        "blue": Vec3((0.0, 0.0, 1.0)),
        "pick": Switch(switch: "detail", on: "red", off: "blue"),
        "twice": Code(inputs: [(name: "x", ty: Float, node: "u")], output: Float, code: "return x * 2.0;"),
    },
    output: (base_color: Some("pick"), roughness: Some("twice")),
)"#;

/// A v4 function with a single-output Code node inside.
const V4_FUNCTION: &str = r#"(
    format_version: 4,
    inputs: [(name: "x", ty: Float)],
    nodes: {
        "x": Input("x"),
        "half": Code(inputs: [(name: "v", ty: Float, node: "x")], output: Float, code: "return v * 0.5;"),
    },
    outputs: { "o": "half" },
)"#;

#[test]
fn the_versions_are_six_and_five() {
    assert_eq!(MATGRAPH_FORMAT_VERSION, 8);
    assert_eq!(MATFUNC_FORMAT_VERSION, 6);
    assert_eq!(
        regia_matgraph::matgraph_migration_sources(),
        vec![1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(regia_matgraph::matfunc_migration_sources(), vec![1, 2, 3, 4, 5]);
}

#[test]
fn a_v5_graph_and_a_v4_function_gain_the_new_fields_and_resave_at_six_and_five() {
    let graph = MaterialGraph::from_ron(V5_GRAPH).expect("a v5 graph loads");
    assert_eq!(graph.format_version, MATGRAPH_FORMAT_VERSION);
    assert!(graph.switches[0].tiers.is_empty(), "tiers default to none");
    let Node::Code { outputs, .. } = &graph.nodes["twice"] else {
        panic!("not a code node");
    };
    assert!(
        outputs.is_empty(),
        "outputs default to none (the single `output`)"
    );
    let written = graph.to_ron().expect("resave");
    assert!(
        written.contains(&format!("format_version: {MATGRAPH_FORMAT_VERSION}")),
        "{written}"
    );
    assert!(
        !written.contains("tiers") && !written.contains("outputs"),
        "the defaults are not written: {written}"
    );
    assert_eq!(MaterialGraph::from_ron(&written).expect("reload"), graph);
    // The v5 file compiles to the same code as its resaved version.
    assert_eq!(
        compile_unvalidated(&graph).expect("compiles").wgsl,
        compile_unvalidated(&MaterialGraph::from_ron(&written).expect("reload"))
            .expect("compiles")
            .wgsl
    );

    let function = MaterialFunction::from_ron(V4_FUNCTION).expect("a v4 function loads");
    assert_eq!(function.format_version, MATFUNC_FORMAT_VERSION);
    let Node::Code { outputs, .. } = &function.nodes["half"] else {
        panic!("not a code node");
    };
    assert!(outputs.is_empty());
    let written = function.to_ron().expect("resave");
    assert!(
        written.contains(&format!("format_version: {MATFUNC_FORMAT_VERSION}")),
        "{written}"
    );
    assert_eq!(MaterialFunction::from_ron(&written).expect("reload"), function);
}

#[test]
fn a_newer_version_word_is_refused() {
    let newer_g = MATGRAPH_FORMAT_VERSION + 1;
    let graph = V5_GRAPH.replace("format_version: 5", &format!("format_version: {newer_g}"));
    match MaterialGraph::from_ron(&graph) {
        Err(FormatError::NewerVersion { found, expected })
            if found == newer_g && expected == MATGRAPH_FORMAT_VERSION => {}
        other => panic!("a newer graph must be refused with a version error: {other:?}"),
    }
    let newer_f = MATFUNC_FORMAT_VERSION + 1;
    let function = V4_FUNCTION.replace("format_version: 4", &format!("format_version: {newer_f}"));
    match MaterialFunction::from_ron(&function) {
        Err(FormatError::NewerVersion { found, expected })
            if found == newer_f && expected == MATFUNC_FORMAT_VERSION => {}
        other => panic!("a newer function must be refused with a version error: {other:?}"),
    }
    // The current versions load.
    MaterialGraph::from_ron(&V5_GRAPH.replace(
        "format_version: 5",
        &format!("format_version: {MATGRAPH_FORMAT_VERSION}"),
    ))
    .expect("current graph");
    MaterialFunction::from_ron(&V4_FUNCTION.replace(
        "format_version: 4",
        &format!("format_version: {MATFUNC_FORMAT_VERSION}"),
    ))
    .expect("current function");
}

/// `detail` is off by default, on for Desktop Ultra, explicitly off for Mobile Low.
fn tiered_graph() -> MaterialGraph {
    let mut graph = MaterialGraph::from_ron(V5_GRAPH).expect("loads");
    graph.switches[0].tiers = BTreeMap::from([
        ("DesktopUltra".to_string(), true),
        ("MobileLow".to_string(), false),
    ]);
    graph
}

#[test]
fn a_switch_with_a_tier_set_compiles_to_the_tier_it_names() {
    let graph = tiered_graph();
    let none = BTreeMap::new();
    let ultra = compile_with_tier(&graph, &none, Some("DesktopUltra")).expect("ultra compiles");
    assert!(ultra.switches["detail"], "the tier's value");
    assert!(
        ultra.wgsl.contains("vec3<f32>(1.0, 0.0, 0.0)"),
        "red branch: {}",
        ultra.wgsl
    );
    assert!(
        !ultra.wgsl.contains("vec3<f32>(0.0, 0.0, 1.0)"),
        "blue is not emitted"
    );
    let mobile = compile_with_tier(&graph, &none, Some("MobileLow")).expect("mobile compiles");
    assert!(!mobile.switches["detail"]);
    assert!(
        mobile.wgsl.contains("vec3<f32>(0.0, 0.0, 1.0)"),
        "{}",
        mobile.wgsl
    );
    // A tier the switch does not name, and no tier, use the declared default.
    let deck = compile_unvalidated_with_tier(&graph, &none, Some("Deck")).expect("deck compiles");
    assert!(!deck.switches["detail"]);
    assert_eq!(deck.wgsl, mobile.wgsl);
    assert_eq!(compile(&graph).expect("default").wgsl, mobile.wgsl);
    // Tiers with one switch-value set share one permutation (one pipeline key).
    assert_eq!(deck.key, mobile.key);
    assert_ne!(ultra.key, mobile.key);
    // An instance override wins over the tier.
    let off = BTreeMap::from([("detail".to_string(), false)]);
    let overridden = compile_unvalidated_with_tier(&graph, &off, Some("DesktopUltra")).expect("compiles");
    assert!(!overridden.switches["detail"]);
    assert_eq!(
        graph.tier_switches("DesktopUltra"),
        BTreeMap::from([("detail".to_string(), true)])
    );
    assert_eq!(graph.tier_switches("Deck"), BTreeMap::new());

    // The tier round-trips through the file.
    let text = graph.to_ron().expect("write");
    assert!(text.contains("tiers"), "{text}");
    assert_eq!(MaterialGraph::from_ron(&text).expect("reload"), graph);

    // Unknown tier names are refused: at load, at compile, and as the tier asked for.
    let bad = text.replace("\"MobileLow\"", "\"Potato\"");
    match MaterialGraph::from_ron(&bad) {
        Err(FormatError::Param(message)) => {
            assert!(
                message.contains("Potato") && message.contains("detail"),
                "{message}"
            );
        }
        other => panic!("an unknown tier must be refused: {other:?}"),
    }
    let mut built = graph.clone();
    built.switches[0].tiers.insert("Potato".into(), true);
    let err = compile_unvalidated(&built).expect_err("unknown tier");
    assert!(
        err.0
            .iter()
            .any(|e| e.node.as_deref() == Some("switch:detail") && e.message.contains("Potato")),
        "{err:?}"
    );
    let err = compile_unvalidated_with_tier(&graph, &none, Some("Potato")).expect_err("unknown tier asked");
    assert!(err.0.iter().any(|e| e.message.contains("Potato")), "{err:?}");
}

fn input(name: &str, node: &str) -> CodeInput {
    CodeInput {
        name: name.into(),
        ty: ValueType::Float,
        node: node.into(),
    }
}

fn output(name: &str, ty: ValueType) -> CodeOutput {
    CodeOutput {
        name: name.into(),
        ty,
    }
}

/// One Code node with a `Float` output `a` and a `Vec3` output `b`; readers name `split.a` and
/// `split.b`.
fn two_output_graph() -> MaterialGraph {
    let mut graph = MaterialGraph::new("split");
    graph.nodes.insert("k".into(), Node::Float(0.25));
    graph.nodes.insert(
        "split".into(),
        Node::Code {
            inputs: vec![input("x", "k")],
            textures: Vec::new(),
            output: ValueType::Float,
            outputs: vec![output("a", ValueType::Float), output("b", ValueType::Vec3)],
            code: "a = x * 2.0;\nb = vec3<f32>(x, 1.0 - x, 0.5);".into(),
        },
    );
    graph
        .nodes
        .insert("rough".into(), Node::Saturate("split.a".into()));
    graph.output.roughness = Some("rough".into());
    graph.output.base_color = Some("split.b".into());
    graph
}

#[test]
fn a_code_node_with_two_outputs_typechecks_both() {
    let graph = two_output_graph();
    // The full compile composes the code into the host shaders (naga validates it).
    let compiled = compile(&graph).expect("both outputs typecheck and validate");
    assert_eq!(compiled.node_types.get("rough"), Some(&ValueType::Float));
    assert!(
        compiled.wgsl.contains("struct mg_code_"),
        "a struct per node: {}",
        compiled.wgsl
    );
    assert!(compiled.wgsl.contains(".a"), "{}", compiled.wgsl);
    assert!(compiled.wgsl.contains(".b"), "{}", compiled.wgsl);
    // The node's text round-trips.
    let text = graph.to_ron().expect("write");
    assert!(text.contains("outputs"), "{text}");
    assert_eq!(MaterialGraph::from_ron(&text).expect("reload"), graph);

    // Each output keeps its own type: a Float output cannot drive a Vec3 slot, nor a Vec3 a Float.
    let mut swapped = graph.clone();
    swapped.output.base_color = Some("split.a".into());
    let err = compile_unvalidated(&swapped).expect_err("Float into base_color");
    assert!(
        err.0
            .iter()
            .any(|e| e.node.as_deref() == Some("output:base_color")),
        "{err:?}"
    );
    let mut wrong = graph.clone();
    wrong.nodes.insert("rough".into(), Node::Length("split.b".into()));
    compile_unvalidated(&wrong).expect("Length of the Vec3 output is a Float");
    wrong
        .nodes
        .insert("rough".into(), Node::Saturate("split.b".into()));
    let err = compile_unvalidated(&wrong).expect_err("a Vec3 into roughness");
    assert!(
        err.0
            .iter()
            .any(|e| e.node.as_deref() == Some("output:roughness")),
        "{err:?}"
    );

    // Reading the node without an output, or an output it does not declare, is an error at the reader.
    for (read, why) in [
        ("split", "split.<output>"),
        ("split.c", "no output `c`"),
        ("k.a", "no outputs"),
    ] {
        let mut bad = graph.clone();
        bad.nodes.insert("rough".into(), Node::Saturate(read.into()));
        let err = compile_unvalidated(&bad).expect_err(read);
        assert!(
            err.0
                .iter()
                .any(|e| e.node.as_deref() == Some("rough") && e.message.contains(why)),
            "{read}: {err:?}"
        );
    }

    // Output names are checked like input names.
    let mut clash = graph.clone();
    if let Some(Node::Code { outputs, .. }) = clash.nodes.get_mut("split") {
        outputs[1].name = "x".into();
    }
    let err = compile_unvalidated(&clash).expect_err("an output named like an input");
    assert!(
        err.0.iter().any(|e| e.node.as_deref() == Some("split")),
        "{err:?}"
    );
}

#[test]
fn a_failing_two_output_code_node_previews_magenta_on_every_output() {
    let mut graph = two_output_graph();
    if let Some(Node::Code { code, .. }) = graph.nodes.get_mut("split") {
        *code = "a = undefined_name;".into();
    }
    let (compiled, errors) = compile_lenient(&graph).expect("the lenient compile still previews");
    assert!(
        errors.iter().any(|e| e.node.as_deref() == Some("split")),
        "{errors:?}"
    );
    assert!(
        compiled.wgsl.contains("vec3<f32>(1.0, 0.0, 1.0)"),
        "magenta b: {}",
        compiled.wgsl
    );
}

#[test]
fn a_two_output_code_node_inside_a_function_reads_through_the_call() {
    let function = r#"(
        format_version: 5,
        inputs: [(name: "x", ty: Float)],
        nodes: {
            "x": Input("x"),
            "split": Code(
                inputs: [(name: "v", ty: Float, node: "x")],
                output: Float,
                outputs: [(name: "lo", ty: Float), (name: "hi", ty: Vec3)],
                code: "lo = v * 0.5;\nhi = vec3<f32>(v);",
            ),
        },
        outputs: { "lo": "split.lo", "hi": "split.hi" },
    )"#;
    let function = MaterialFunction::from_ron(function).expect("a v5 function with outputs loads");
    let mut graph = MaterialGraph::new("calls");
    graph
        .functions
        .insert("f".into(), FunctionSource::Inline(function));
    graph.nodes.insert("k".into(), Node::Float(0.5));
    graph.nodes.insert(
        "lo".into(),
        Node::Call {
            function: "f".into(),
            args: BTreeMap::from([("x".to_string(), "k".to_string())]),
            output: Some("lo".into()),
        },
    );
    graph.nodes.insert(
        "hi".into(),
        Node::Call {
            function: "f".into(),
            args: BTreeMap::from([("x".to_string(), "k".to_string())]),
            output: Some("hi".into()),
        },
    );
    graph.output.roughness = Some("lo".into());
    graph.output.base_color = Some("hi".into());
    let compiled = compile(&graph).expect("both outputs read through the calls");
    assert_eq!(
        compiled.function_calls, 1,
        "the two calls share one expansion (ADR-7730)"
    );
    assert_eq!(
        compiled.wgsl.matches("fn mg_code_").count(),
        1,
        "one Code function for both outputs: {}",
        compiled.wgsl
    );
    // The tier field is plain data on the declaration.
    let decl = SwitchDecl {
        name: "s".into(),
        default: true,
        tiers: BTreeMap::new(),
    };
    assert!(decl.tiers.is_empty());
}

/// The format-v6 Code node under the KI-ED-075 loop cap: a Code node with
/// several outputs whose body loops forever is capped, and the cap returns the node's outputs
/// struct (each field magenta), so the composed shader validates. Before the merge fix the cap
/// returned the node's single `output` magenta (`f32`) from a function returning `split_out`.
#[test]
fn a_looping_code_node_with_two_outputs_is_capped_with_its_struct() {
    let mut graph = two_output_graph();
    if let Some(Node::Code { code, .. }) = graph.nodes.get_mut("split") {
        *code = "a = x;\nloop {\n  a = a + x;\n}\nb = vec3<f32>(a, 0.0, 0.0);".into();
    }
    let compiled = compile(&graph).unwrap_or_else(|e| panic!("the capped loop validates: {e}"));
    assert!(
        compiled.wgsl.contains(regia_matgraph::code::LOOP_GUARD_NAME),
        "the loop is capped: {}",
        compiled.wgsl
    );
    assert!(
        compiled.wgsl.contains("_out(f32(1.0), vec3<f32>(1.0, 0.0, 1.0))"),
        "the cap returns the outputs struct in magenta: {}",
        compiled.wgsl
    );
}
