// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for the editor matcap view mode and agent protocol surface (ADR-15975).
//!
//! Verifies:
//! 1. `editor.set_matcap` / `editor.get_matcap` switch a pane into matcap view, load built-in
//!    presets or a session-custom PNG, and switch back to Lit.
//! 2. Capturing via `editor.capture_viewport` in matcap mode differs from Lit and matches the
//!    expected synthetic matcap texel at the mesh centre.
//! 3. `regia_agent` (`render.set_matcap`, `render.get_matcap`, `render.set_debug_view`) switches
//!    the runtime debug view to matcap and back.

use regia_agent::{LocalReply, call_local};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_editor::views::{ViewMode, ViewportLayout};
use regia_render::{DebugView, DebugViewMode, MatcapSettings};
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

static SERIAL_GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn device() -> regia_render::RenderDevice {
    match regia_render::RenderDevice::headless() {
        Ok(device) => device,
        Err(err) => panic!("no GPU adapter (install Mesa lavapipe or use WARP): {err}"),
    }
}

fn editor_call(
    world: &mut World,
    name: &str,
    params: Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let methods = regia_editor::viewport_agent::methods();
    let (_, handler) = methods
        .iter()
        .find(|(schema, _)| schema.name == name)
        .unwrap_or_else(|| panic!("editor method `{name}` not registered"));
    handler(world, &params)
}

fn agent_call(
    world: &mut World,
    name: &str,
    params: Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    match call_local(world, name, params, Some("matcap-editor-test")) {
        LocalReply::Done(res) => res,
        LocalReply::Pending(_) => panic!("unexpected deferred reply for {name}"),
    }
}

fn editor_scene() -> World {
    let mut world = World::new();
    world.spawn(Transform {
        translation: Vec3::new(0.0, 0.5, 0.0),
        scale: Vec3::splat(1.8),
        ..Default::default()
    });
    world
}

fn decode_png_rgba(b64: &str) -> egui::ColorImage {
    let bytes = regia_editor::reference::base64_decode(b64).expect("base64");
    regia_editor::reference::decode_image(&bytes).expect("png decode")
}

#[test]
fn editor_agent_switches_matcap_and_back_with_screenshots() {
    let _gpu = SERIAL_GPU
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let device = device();
    let mut world = editor_scene();
    world.insert_resource(device);

    // Initial state: Lit view, default Clay preset.
    let initial = editor_call(&mut world, "editor.get_matcap", json!({})).expect("get_matcap");
    assert_eq!(initial["view_mode"], "lit");
    assert_eq!(initial["matcap"]["preset"], "clay");

    // Baseline Lit screenshot through the agent surface.
    let lit_cap = editor_call(
        &mut world,
        "editor.capture_viewport",
        json!({ "width": 128, "height": 96 }),
    )
    .expect("lit capture");
    let lit_img = decode_png_rgba(lit_cap["png_base64"].as_str().expect("lit png"));

    // Switch to Matcap with a uniform synthetic magenta-teal PNG so the matcap colour is unmistakable.
    let matcap_color = egui::Color32::from_rgb(208, 72, 164);
    let custom_png =
        regia_editor::render::viewport_png_base64(&egui::ColorImage::filled([16, 16], matcap_color))
            .expect("encode matcap png");
    let set = editor_call(
        &mut world,
        "editor.set_matcap",
        json!({ "png_base64": custom_png, "enabled": true }),
    )
    .expect("set_matcap custom");
    assert_eq!(set["view_mode"], "matcap");
    assert_eq!(set["matcap"]["kind"], "custom");
    assert_eq!(
        world.resource::<ViewportLayout>().display(0).view_mode,
        ViewMode::Matcap
    );

    let matcap_cap = editor_call(
        &mut world,
        "editor.capture_viewport",
        json!({ "width": 128, "height": 96 }),
    )
    .expect("matcap capture");
    assert_eq!(matcap_cap["info"]["view_mode"], "matcap");
    let matcap_img = decode_png_rgba(matcap_cap["png_base64"].as_str().expect("matcap png"));
    assert_ne!(
        lit_img.pixels, matcap_img.pixels,
        "matcap screenshot must differ from Lit"
    );

    // Mesh pixels in the matcap screenshot match the constant custom matcap colour within 2/255.
    let hits = matcap_img
        .pixels
        .iter()
        .filter(|p| {
            p.r().abs_diff(matcap_color.r()) <= 2
                && p.g().abs_diff(matcap_color.g()) <= 2
                && p.b().abs_diff(matcap_color.b()) <= 2
        })
        .count();
    assert!(
        hits >= 50,
        "expected mesh pixels in matcap screenshot to match custom matcap {matcap_color:?}, got only {hits} hits"
    );

    // Switch to a built-in preset and verify.
    let preset =
        editor_call(&mut world, "editor.set_matcap", json!({ "preset": "chrome" })).expect("set preset");
    assert_eq!(preset["view_mode"], "matcap");
    assert_eq!(preset["matcap"]["kind"], "builtin");
    assert_eq!(preset["matcap"]["preset"], "chrome");

    // Reject invalid inputs without mutating state.
    assert!(
        editor_call(
            &mut world,
            "editor.set_matcap",
            json!({ "preset": "nonexistent" })
        )
        .is_err()
    );
    assert!(
        editor_call(
            &mut world,
            "editor.set_matcap",
            json!({ "preset": "clay", "png_base64": custom_png })
        )
        .is_err()
    );

    // Switch back to Lit and verify the screenshot matches the baseline Lit image.
    let back =
        editor_call(&mut world, "editor.set_matcap", json!({ "enabled": false })).expect("disable matcap");
    assert_eq!(back["view_mode"], "lit");
    assert_eq!(
        world.resource::<ViewportLayout>().display(0).view_mode,
        ViewMode::Lit
    );
    let restored_cap = editor_call(
        &mut world,
        "editor.capture_viewport",
        json!({ "width": 128, "height": 96 }),
    )
    .expect("restored lit capture");
    let restored_img = decode_png_rgba(restored_cap["png_base64"].as_str().expect("restored png"));
    assert_eq!(
        lit_img.pixels, restored_img.pixels,
        "switching back from matcap to lit must restore the Lit image"
    );
}

#[test]
fn regia_agent_render_matcap_switches_mode_and_preset() {
    let mut world = World::new();
    world.init_resource::<regia_app::Time>();
    world.insert_resource(DebugView::default());
    world.insert_resource(MatcapSettings::default());

    // `render.get_debug_view` lists `matcap`.
    let dbg = agent_call(&mut world, "render.get_debug_view", json!({})).expect("get_debug_view");
    let modes = dbg["modes"].as_array().expect("modes array");
    assert!(
        modes.iter().any(|m| m == "matcap"),
        "render.get_debug_view must list matcap"
    );

    // `render.set_matcap` switches to matcap and selects preset.
    let set = agent_call(
        &mut world,
        "render.set_matcap",
        json!({ "enabled": true, "preset": "ceramic" }),
    )
    .expect("render.set_matcap");
    assert_eq!(set["active"], true);
    assert_eq!(set["mode"], "matcap");
    assert_eq!(set["matcap"]["preset"], "ceramic");
    assert_eq!(world.resource::<DebugView>().mode, DebugViewMode::Matcap);

    // `render.get_matcap` reads back the active state.
    let get = agent_call(&mut world, "render.get_matcap", json!({})).expect("render.get_matcap");
    assert_eq!(get["active"], true);
    assert_eq!(get["matcap"]["preset"], "ceramic");

    // Disable switches back to Lit.
    let off = agent_call(&mut world, "render.set_matcap", json!({ "enabled": false }))
        .expect("render.set_matcap off");
    assert_eq!(off["active"], false);
    assert_eq!(off["mode"], "lit");
    assert_eq!(world.resource::<DebugView>().mode, DebugViewMode::Lit);
}
