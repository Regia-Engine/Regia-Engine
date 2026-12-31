// SPDX-License-Identifier: MPL-2.0
//! Agent integration tests for `editor.theme_tokens` and `editor.theme_contrast_report` (ADR-15346), exercising
//! token listing, alias resolution across modes, and the WCAG 2.x contrast gate through the editor
//! agent dispatcher.

use regia_agent::extension::AgentExtension;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    if world.get_resource::<AgentExtension>().is_none() {
        regia_editor::agent_ext::install(world);
    }
    let extension = world.resource::<AgentExtension>().clone();
    let Some((_, handler)) = extension.method(method) else {
        return Err(format!("{method} is not registered"));
    };
    handler(world, &params).map_err(|e| {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| e.message.clone(), str::to_owned)
    })
}

#[test]
fn theme_tokens_lists_and_resolves_aliases_across_modes() {
    let mut world = World::new();
    let listed = call(
        &mut world,
        "editor.theme_tokens",
        json!({ "action": "list", "theme": "regia-brand", "mode": "dark" }),
    )
    .expect("editor.theme_tokens list");
    assert_eq!(listed["theme"], json!("regia-brand"));
    assert_eq!(listed["mode"], json!("dark"));
    let modes = listed["modes"].as_array().expect("modes array");
    for required_mode in ["dark", "light", "high-contrast", "amoled"] {
        assert!(
            modes.iter().any(|m| m == required_mode),
            "missing mode {required_mode} in {modes:?}"
        );
    }
    assert!(listed["count"].as_u64().unwrap_or(0) > 40);

    // Resolve a semantic color alias in dark (Piercing Graphite) and light (Paper).
    let dark_panel = call(
        &mut world,
        "editor.theme_tokens",
        json!({ "action": "resolve", "theme": "regia-brand", "mode": "dark", "key": "surface.panel" }),
    )
    .expect("resolve dark surface.panel");
    assert_eq!(dark_panel["value"], json!("#18181b"));
    assert!(
        dark_panel["alias_chain"]
            .as_array()
            .is_some_and(|chain| chain.len() >= 2),
        "expected semantic -> primitive alias chain: {dark_panel}"
    );

    let light_panel = call(
        &mut world,
        "editor.theme_tokens",
        json!({ "action": "resolve", "theme": "regia-brand", "mode": "light", "key": "surface.panel" }),
    )
    .expect("resolve light surface.panel");
    assert_eq!(light_panel["value"], json!("#ece7db"));

    // Resolve radius, spacing and type-size tokens.
    let radius = call(
        &mut world,
        "editor.theme_tokens",
        json!({ "action": "resolve", "theme": "regia-brand", "mode": "dark", "key": "radius.control" }),
    )
    .expect("resolve radius.control");
    assert_eq!(radius["value"], json!("4"));

    // Game-UI theme uses the same token model.
    let ui_accent = call(
        &mut world,
        "editor.theme_tokens",
        json!({ "action": "resolve", "theme": "regia-ui", "mode": "dark", "key": "color.accent" }),
    )
    .expect("resolve regia-ui color.accent");
    assert_eq!(ui_accent["value"], json!("#3d9df0"));

    // Refusals carry stable error codes.
    assert_eq!(
        call(
            &mut world,
            "editor.theme_tokens",
            json!({ "action": "resolve", "theme": "regia-brand" })
        )
        .expect_err("key required"),
        "theme_key_required"
    );
    assert_eq!(
        call(
            &mut world,
            "editor.theme_tokens",
            json!({ "action": "resolve", "theme": "regia-brand", "key": "no.such.token" })
        )
        .expect_err("unknown token"),
        "theme_unknown_token"
    );
    assert_eq!(
        call(
            &mut world,
            "editor.theme_tokens",
            json!({ "action": "list", "theme": "regia-brand", "mode": "neon" })
        )
        .expect_err("unknown mode"),
        "theme_unknown_mode"
    );
}

#[test]
fn theme_contrast_report_gates_all_modes_for_editor_and_ui_themes() {
    let mut world = World::new();
    let report = call(
        &mut world,
        "editor.theme_contrast_report",
        json!({ "theme": "all", "level": "aa" }),
    )
    .expect("editor.theme_contrast_report");
    assert_eq!(report["passed"], json!(true), "contrast failures: {report}");
    assert_eq!(report["failing"], json!(0));
    assert!(report["total"].as_u64().unwrap_or(0) > 100);
    let rows = report["rows"].as_array().expect("rows");
    assert!(
        rows.iter()
            .any(|r| r["theme"] == "regia-brand" && r["mode"] == "dark"),
        "missing regia-brand dark rows"
    );
    assert!(
        rows.iter()
            .any(|r| r["theme"] == "regia-brand" && r["mode"] == "light"),
        "missing regia-brand light rows"
    );
    assert!(
        rows.iter()
            .any(|r| r["theme"] == "regia-brand" && r["mode"] == "high-contrast"),
        "missing regia-brand high-contrast rows"
    );
    assert!(
        rows.iter()
            .any(|r| r["theme"] == "regia-ui" && r["mode"] == "dark"),
        "missing regia-ui dark rows"
    );
    for row in rows {
        let ratio = row["ratio"].as_f64().expect("ratio");
        let required = row["required"].as_f64().expect("required");
        assert!(ratio >= required, "row below threshold: {row}");
    }

    // High-contrast mode passes AAA as well.
    let hc_aaa = call(
        &mut world,
        "editor.theme_contrast_report",
        json!({ "theme": "regia-brand", "mode": "high-contrast", "level": "aaa" }),
    )
    .expect("high-contrast aaa");
    assert_eq!(hc_aaa["passed"], json!(true), "{hc_aaa}");

    // Bad level is refused cleanly.
    assert_eq!(
        call(
            &mut world,
            "editor.theme_contrast_report",
            json!({ "level": "ultra" })
        )
        .expect_err("bad level"),
        "theme_bad_level"
    );
}
