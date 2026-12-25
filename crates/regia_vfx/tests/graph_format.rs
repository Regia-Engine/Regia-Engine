// SPDX-License-Identifier: MPL-2.0
//! `.vfx.ron` v10 `render.graph` (ADR-16099) at the format level: a billboard or stretched
//! emitter naming a particle material graph round-trips; a v9 file refuses the field; the
//! validator refuses what the graph billboard pipelines cannot draw. No GPU.

use regia_vfx::format::{BlendMode, RenderMode, VfxFormatError, VfxSystemDef};

/// A one-emitter effect at `version` with the render module `render` (a `Billboard` unless the
/// text starts with its mode).
fn effect(version: u32, render: &str) -> String {
    let mode = if render.starts_with("mode:") {
        ""
    } else {
        "mode: Billboard, "
    };
    format!(
        r##"(
    version: {version},
    name: "graphed",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: 1.0, max: 1.0)),
        init: (size: (min: 1.0, max: 1.0), color: [(t: 0.0, color: "#ffffff")]),
        render: ({mode}{render}),
    )],
)"##
    )
}

#[test]
fn a_graph_emitter_round_trips() {
    for (render, mode, blend) in [
        (
            r#"graph: Some("fx/ramp")"#,
            RenderMode::Billboard,
            BlendMode::Additive,
        ),
        (
            r#"mode: Stretched, blend: Alpha, graph: Some("fx/ramp")"#,
            RenderMode::Stretched,
            BlendMode::Alpha,
        ),
    ] {
        let def = VfxSystemDef::from_ron(&effect(10, render)).expect(render);
        let r = &def.emitters[0].render;
        assert_eq!(r.graph.as_deref(), Some("fx/ramp"), "{render}");
        assert_eq!((r.mode, r.blend), (mode, blend), "{render}");
        let saved = def.to_ron().expect("saves");
        let again = VfxSystemDef::from_ron(&saved).expect("reloads");
        assert_eq!(again, def, "{render}");
    }
}

#[test]
fn an_emitter_without_a_graph_saves_without_the_field() {
    let def = VfxSystemDef::from_ron(&effect(10, "blend: Alpha")).expect("v10 parses");
    assert_eq!(def.emitters[0].render.graph, None);
    let saved = def.to_ron().expect("saves");
    // The effect is named "graphed"; the field key is `graph:`.
    assert!(!saved.contains("graph:"), "{saved}");
}

#[test]
fn v9_refuses_the_graph_field() {
    let got = VfxSystemDef::from_ron(&effect(9, r#"graph: Some("fx/ramp")"#));
    match got {
        Err(VfxFormatError::Migration(message)) => {
            assert!(message.contains("graph"), "{message}");
        }
        other => panic!("v9 with a graph: {other:?}"),
    }
}

#[test]
fn the_validator_refuses_what_a_graph_billboard_cannot_draw() {
    for (what, render) in [
        ("empty name", r#"graph: Some("")"#),
        ("mesh mode", r#"mode: Mesh, graph: Some("g")"#),
        ("ribbon mode", r#"mode: Ribbon, graph: Some("g")"#),
        (
            "with a texture",
            r#"graph: Some("g"), texture: Some((name: "t"))"#,
        ),
        (
            "with a material",
            r#"graph: Some("g"), material: Some((shading: Unlit))"#,
        ),
        ("heat haze", r#"heat_haze: 2.0, graph: Some("g")"#),
        ("premultiplied", r#"blend: Premultiplied, graph: Some("g")"#),
    ] {
        let got = VfxSystemDef::from_ron(&effect(10, render));
        assert!(matches!(got, Err(VfxFormatError::Invalid(_))), "{what}: {got:?}");
    }
}
