// SPDX-License-Identifier: MPL-2.0
//! `.vfx.ron` v10 `render.graph` (ADR-16099) on a headless adapter (lavapipe in the gate): an
//! emitter whose particle material graph ramps red to blue over the particle's normalized age
//! shows the ramp's color for the age it has reached (against a constant graph of that color);
//! a graph writing a constant color draws the same pixel as the built-in sprite with that color,
//! within 1/255; a graph name with nothing registered is reported and draws nothing. No golden
//! image: every number comes from the run itself, against a no-particle backdrop frame and a
//! built-in control run.

use std::sync::OnceLock;

use regia_core::math::{Color, Vec3};
use regia_matgraph::MaterialGraph;
use regia_render::RenderDevice;
use regia_vfx::format::{VFX_FORMAT_VERSION, VfxSystemDef};
use regia_vfx::offscreen::VfxHarness;
use regia_vfx::scene::{VfxLibrary, VfxScene};
use regia_vfx::sim::LodInput;
use regia_vfx::{VfxCamera, VfxProfile};

const W: u32 = 160;
const H: u32 = 120;
const DT: f32 = 1.0 / 60.0;
/// Where the particle sits: 2.5 m above the backdrop's ground plane, at the screen center.
const AT: Vec3 = Vec3::new(0.0, 2.5, 0.0);
/// The particles' lifetime: one frame is 1/120 of the normalized age.
const LIFETIME: f32 = 2.0;

fn device() -> &'static RenderDevice {
    static DEVICE: OnceLock<RenderDevice> = OnceLock::new();
    DEVICE.get_or_init(|| match RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no headless GPU (lavapipe?): {err}"),
    })
}

fn profile() -> VfxProfile {
    VfxProfile {
        particle_capacity: 1024,
        soft_particle_res: regia_vfx::gpu::SoftParticleRes::Full,
        ..VfxProfile::desktop_high()
    }
}

/// One still particle at `AT`, 2 m across, with the hex start color `color` and the render
/// module `render` (RON fields inside `render: ( ... )`).
fn effect(color: &str, render: &str) -> VfxSystemDef {
    VfxSystemDef::from_ron(&format!(
        r##"(
    version: {VFX_FORMAT_VERSION},
    name: "graphed",
    emitters: [(
        name: "e",
        spawn: (mode: Burst(1), lifetime: (min: {LIFETIME:?}, max: {LIFETIME:?})),
        init: (size: (min: 2.0, max: 2.0), color: [(t: 0.0, color: "{color}")]),
        render: ({render}),
    )],
)"##
    ))
    .expect("test effect parses")
}

/// A particle-domain graph from its `nodes` and `output` RON.
fn graph(name: &str, nodes: &str, output: &str) -> MaterialGraph {
    MaterialGraph::from_ron(&format!(
        "(format_version: 8, name: \"{name}\", domain: Particle, nodes: {{ {nodes} }}, output: ({output}))"
    ))
    .expect("test graph parses")
}

/// What one run produced.
struct Run {
    pixels: Vec<u8>,
    graph_issues: Vec<(String, &'static str)>,
}

/// Plays `def` (or nothing) for `frames` frames with `graphs` registered and returns the last
/// frame.
fn run(def: Option<VfxSystemDef>, graphs: Vec<(&str, MaterialGraph)>, frames: u32) -> Run {
    let mut library = VfxLibrary::new();
    for (name, graph) in &graphs {
        library.add_material_graph(name, graph).expect("test graph cooks");
    }
    let spawn = def.as_ref().map(|d| d.name.clone());
    if let Some(def) = def {
        library.add(def).expect("valid effect");
    }
    let mut scene = VfxScene::new(library);
    if let Some(name) = spawn {
        scene.spawn(&name, AT, Vec3::Z, 3).expect("spawned");
    }
    let camera = VfxCamera::looking_at(AT + Vec3::new(0.0, 0.0, -6.0), AT);
    let mut harness = VfxHarness::new(device(), profile()).expect("harness");
    let mut last = None;
    for _ in 0..frames {
        scene.update(
            DT,
            &LodInput {
                camera_pos: camera.eye,
            },
            1024,
        );
        scene.upload(harness.gpu());
        last = Some(harness.render(device(), &camera, W, H, DT).expect("frame"));
    }
    Run {
        pixels: last.expect("frames ran").pixels,
        graph_issues: scene
            .graph_issues()
            .iter()
            .map(|(name, (code, _))| (name.clone(), *code))
            .collect(),
    }
}

/// Mean RGB of the 5 × 5 pixels around the screen center, where the particle sits.
fn centre(frame: &[u8]) -> [f64; 3] {
    let (x, y) = (W / 2, H / 2);
    let mut sum = [0.0f64; 3];
    let mut n = 0.0;
    for v in y - 2..=y + 2 {
        for u in x - 2..=x + 2 {
            let i = ((v * W + u) * 4) as usize;
            for c in 0..3 {
                sum[c] += f64::from(frame[i + c]);
            }
            n += 1.0;
        }
    }
    sum.map(|s| s / n)
}

fn max_diff(a: [f64; 3], b: [f64; 3]) -> f64 {
    (0..3).map(|c| (a[c] - b[c]).abs()).fold(0.0, f64::max)
}

/// The center of a sprite drawn by a graph writing the constant linear color `rgb` after
/// `frames` frames: the control for "the ramp reached this color" (a constant graph draws like
/// the built-in sprite, [`a_constant_color_graph_matches_the_built_in_sprite_within_one_level`]).
fn constant_graph(rgb: [f32; 3], frames: u32) -> [f64; 3] {
    let [r, g, b] = rgb;
    let flat = graph(
        "flat",
        &format!(r#""c": Vec3(({r:?}, {g:?}, {b:?})), "a": Float(1.0)"#),
        r#"base_color: Some("c"), alpha: Some("a")"#,
    );
    let drawn = run(
        Some(effect(
            "#ffffff",
            r#"mode: Billboard, blend: Alpha, graph: Some("fx/flat")"#,
        )),
        vec![("fx/flat", flat)],
        frames,
    );
    assert!(drawn.graph_issues.is_empty(), "{:?}", drawn.graph_issues);
    centre(&drawn.pixels)
}

/// The linear color a hex start color decodes to: the graph's constants use it, so both paths
/// start from the same number.
fn linear(hex: &str) -> [f32; 3] {
    let c = Color::from_hex(hex).expect("hex").to_vec4();
    [c.x, c.y, c.z]
}

#[test]
fn a_constant_color_graph_matches_the_built_in_sprite_within_one_level() {
    const HEX: &str = "#4d99cc";
    let back = centre(&run(None, Vec::new(), 4).pixels);
    let graph_px = constant_graph(linear(HEX), 4);
    let builtin_px = {
        let r = run(
            Some(effect(HEX, "mode: Billboard, blend: Alpha, sprite: HardDisc")),
            Vec::new(),
            4,
        );
        centre(&r.pixels)
    };
    println!("backdrop {back:?} graph {graph_px:?} built-in {builtin_px:?}");
    assert!(
        max_diff(graph_px, back) > 20.0,
        "the graph sprite covers the center: {graph_px:?} over {back:?}"
    );
    assert!(
        max_diff(graph_px, builtin_px) <= 1.0,
        "graph {graph_px:?} against built-in {builtin_px:?}"
    );
}

#[test]
fn an_age_ramp_graph_shows_the_color_of_the_age_it_reached() {
    let ramp = || {
        graph(
            "age_ramp",
            r#""age": Input("age"), "red": Vec3((1.0, 0.0, 0.0)), "blue": Vec3((0.0, 0.0, 1.0)),
               "ramp": Lerp(a: "red", b: "blue", t: "age"), "one": Float(1.0)"#,
            r#"base_color: Some("ramp"), alpha: Some("one")"#,
        )
    };
    let def = || {
        effect(
            "#ffffff",
            r#"mode: Billboard, blend: Alpha, graph: Some("fx/age_ramp")"#,
        )
    };
    // 30 and 90 frames of a 2 s life: a quarter and three quarters of the way.
    let mut seen = Vec::new();
    for (frames, age) in [(30u32, 0.25f32), (90, 0.75)] {
        let drawn = run(Some(def()), vec![("fx/age_ramp", ramp())], frames);
        assert!(drawn.graph_issues.is_empty(), "{:?}", drawn.graph_issues);
        let px = centre(&drawn.pixels);
        // The ramp's color at that age as a constant; one frame either side of the age moves a
        // channel by 1/120 of its range.
        let want = constant_graph([1.0 - age, 0.0, age], frames);
        println!("age {age}: ramp {px:?}, constant at that age {want:?}");
        assert!(
            max_diff(px, want) <= 4.0,
            "age {age}: graph {px:?} against {want:?}"
        );
        seen.push(px);
    }
    let (early, late) = (seen[0], seen[1]);
    assert!(
        early[0] > early[2] + 20.0,
        "a quarter of the way the ramp is mostly red: {early:?}"
    );
    assert!(
        late[2] > late[0] + 20.0,
        "three quarters of the way the ramp is mostly blue: {late:?}"
    );
}

#[test]
fn a_missing_graph_is_reported_and_draws_nothing() {
    let back = run(None, Vec::new(), 4);
    let missing = run(
        Some(effect(
            "#ffffff",
            r#"mode: Billboard, blend: Alpha, graph: Some("fx/nowhere")"#,
        )),
        Vec::new(),
        4,
    );
    assert_eq!(
        missing.graph_issues,
        vec![("fx/nowhere".to_string(), "missing_graph")]
    );
    assert!(
        missing.pixels == back.pixels,
        "an emitter whose graph is missing draws nothing"
    );
}
