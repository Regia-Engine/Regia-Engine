// SPDX-License-Identifier: MPL-2.0
//! Material graph known-issue fixes over the real editor socket (ADR-10203, v0.8 KI-ED-072 to
//! KI-ED-075), on the software adapter: a Code node's loop is capped in the WGSL the editor
//! compiles and the counter's name is refused at its line; a material function tab's own node
//! renders a swatch (a PNG with the expected gray); the Problems answer carries the animation
//! graph rows. No golden image, no timing.

use super::*;
use regia_test_utils::write_atomic;

const FUNCTION: &str = r#"(
    format_version: 4,
    name: "wear",
    inputs: [(name: "x", ty: Vec3)],
    nodes: { "x": Input("x"), "k": Float(0.5), "out": Mul("x", "k") },
    outputs: { "out": "out" },
)"#;

const GRAPH: &str = r#"(
    format_version: 5,
    functions: { "wear": File("wear.matfunc.ron") },
    nodes: {
        "c": Vec3((1.0, 1.0, 1.0)),
        "f": Float(0.25),
        "w": Call(function: "wear", args: { "x": "c" }, output: None),
        "spin": Code(
            inputs: [(name: "a", ty: Float, node: "f")],
            textures: [],
            output: Float,
            code: "var x = 0.0;\nloop {\n  x = x + a;\n  if x < -1.0 { break; }\n}\nreturn x;",
        ),
    },
    output: (base_color: Some("w"), roughness: Some("spin")),
)"#;

#[test]
fn the_material_graph_fixes_answer_over_the_socket() {
    let Some(icd) = lavapipe_icd() else {
        eprintln!("skip: no lavapipe driver manifest in /usr/share/vulkan/icd.d");
        return;
    };
    let fixture = Fixture::new("headless-matgraph-ki");
    let folder = fixture.0.join("assets/m");
    std::fs::create_dir_all(&folder).expect("assets/m");
    write_atomic(&folder.join("wear.matfunc.ron"), FUNCTION.as_bytes()).expect("function");
    write_atomic(&folder.join("g.matgraph.ron"), GRAPH.as_bytes()).expect("graph");
    let mut editor = Editor::start_with(
        &fixture,
        &[],
        &[
            ("VK_ICD_FILENAMES", icd.as_str()),
            ("VK_LOADER_DRIVERS_SELECT", "*lvp*"),
        ],
    );
    editor.event("ready", &fixture);
    let mut client = connect(&fixture);
    call(
        &mut client,
        "editor.matgraph_open",
        json!({ "path": "assets/m/g.matgraph.ron" }),
    );
    // KI-ED-075: the never-ending loop is capped in the code the editor compiles.
    let compiled = call(
        &mut client,
        "editor.matgraph_compile",
        json!({ "include_wgsl": true }),
    );
    let wgsl = compiled["wgsl"].as_str().unwrap_or_default();
    assert!(
        wgsl.contains("mg_loop_guard >= 8192u"),
        "the loop is capped: {compiled}"
    );
    call(
        &mut client,
        "editor.matgraph_code_set",
        json!({ "node": "spin", "code": "var mg_loop_guard = a;\nreturn mg_loop_guard;" }),
    );
    let errors = call(
        &mut client,
        "editor.matgraph_code_errors",
        json!({ "node": "spin" }),
    );
    let first = &errors["nodes"][0]["errors"][0];
    assert_eq!(first["code"], "code_restricted", "{errors}");
    assert_eq!(first["line"], 1, "{errors}");
    // KI-ED-073: a function tab's own node renders a swatch (k = 0.5, a gray).
    call(
        &mut client,
        "editor.matgraph_function_open",
        json!({ "path": "assets/m/wear.matfunc.ron" }),
    );
    let swatch = call(
        &mut client,
        "editor.matgraph_node_preview",
        json!({ "node": "k", "size": 64, "timeout_ms": 600_000 }),
    );
    assert!(swatch["png"].is_string(), "a PNG swatch: {}", swatch["size"]);
    let mean = swatch["mean_rgb"][0].as_f64().unwrap_or(0.0);
    assert!(mean > 0.05, "a lit gray: {}", swatch["mean_rgb"]);
    // KI-ED-072: the Problems answer has the animation graph rows (none open: empty).
    let problems = call(&mut client, "editor.problems_panel", json!({}));
    assert_eq!(problems["anim_graph"], json!([]), "{}", problems["anim_graph"]);
    let out = call(&mut client, "agent.shutdown", json!({ "save": false }));
    assert_eq!(out["exiting"], true, "{out}");
    assert_eq!(editor.wait().code(), Some(0), "stderr:\n{}", fixture.log());
}
