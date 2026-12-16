// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for model-driven generative assets:
//! global undo/redo, off-thread PNG validation with bounded preview thumbnailing,
//! session history without prompt persistence, provider tool discovery,
//! NotificationCenter notices, and Command Palette / Tools menu / agent parity.

use std::path::Path;

use regia_agent::extension::{AgentExtension, DeferredReply};
use regia_ecs::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::content_index::ContentIndex;
use regia_editor::extension::events::{EditorEvent, EditorEventBus};
use regia_editor::notifications::Notifications;
use serde_json::{Value, json};

#[derive(Resource)]
struct PendingReply {
    reply: DeferredReply,
    params: Value,
}

fn mock_provider(
    world: &mut World,
    params: &Value,
    reply: DeferredReply,
) -> Result<(), regia_agent::protocol::RpcError> {
    world.insert_resource(PendingReply {
        reply,
        params: params.clone(),
    });
    Ok(())
}

fn setup_world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(regia_editor::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    world.insert_resource(UndoStack::new());
    world.insert_resource(Notifications::default());
    world.insert_resource(EditorEventBus::default());
    regia_editor::agent_ext::install(&mut world);
    let (schema, _) = regia_editor::tools::agent::deferred_methods()
        .into_iter()
        .find(|(s, _)| s.name == "editor.tool_call")
        .expect("editor.tool_call schema");
    world
        .resource_mut::<AgentExtension>()
        .register_deferred(schema, mock_provider);
    let mut permissions = regia_agent::AgentPermissions::default();
    permissions.config.permissions.insert("tools".into());
    permissions.config.permissions.insert("assets".into());
    world.insert_resource(permissions);
    world
}

fn call_gen(world: &mut World, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
    let extension = world.resource::<AgentExtension>().clone();
    let (_, handler) = extension
        .method("editor.generative_asset")
        .expect("editor.generative_asset registered");
    handler(world, &params)
}

fn write_png(root: &Path, rel: &str, width: u32, height: u32, rgba_pixel: [u8; 4]) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).expect("create staging parent");
    }
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
    for _ in 0..(width as usize * height as usize) {
        pixels.extend_from_slice(&rgba_pixel);
    }
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&pixels).expect("png pixels");
        writer.finish().expect("png finish");
    }
    std::fs::write(full, bytes).expect("write png");
}

fn configure_default(world: &mut World) {
    call_gen(
        world,
        json!({
            "action": "configure",
            "tool": "local-provider",
            "method": "texture.generate",
            "model": "user-model"
        }),
    )
    .expect("configure");
}

fn poll_until_not_pending(world: &mut World) -> Value {
    for _ in 0..5000 {
        regia_editor::generative_asset::tick(world);
        let status = call_gen(world, json!({})).expect("status");
        if status["state"] != "pending" {
            return status;
        }
        std::thread::yield_now();
    }
    call_gen(world, json!({})).expect("status after poll")
}

#[test]
fn generative_accept_pushes_global_undo_and_reverts_cleanly() {
    let root = regia_test_utils::TempDir::new("gen_accept_undo");
    let staging_rel = ".regia/generative/undo_test.png";
    write_png(&root, staging_rel, 2, 2, [40, 80, 120, 255]);
    let mut world = setup_world(&root);

    // Pre-scan the content index so we can assert accept/undo/redo invalidate it.
    world.init_resource::<ContentIndex>();
    world.resource_mut::<ContentIndex>().ensure(Some(&root));
    assert!(world.resource::<ContentIndex>().assets().is_empty());
    let event_sub = world.resource_mut::<EditorEventBus>().subscribe(vec![]);

    configure_default(&mut world);
    call_gen(
        &mut world,
        json!({"action": "start", "prompt": "weathered cobblestone", "seed": 42}),
    )
    .expect("start");
    let pending = world.remove_resource::<PendingReply>().expect("pending reply");
    assert_eq!(pending.params["params"]["seed"], 42);
    assert!(
        pending
            .reply
            .send(Ok(json!({"path": staging_rel, "license": "CC0-1.0"})))
    );

    let staged = poll_until_not_pending(&mut world);
    assert_eq!(staged["state"], "staged");

    let accepted = call_gen(
        &mut world,
        json!({"action": "accept", "name": "cobble", "confirm": true}),
    )
    .expect("accept");
    let asset_rel = accepted["path"].as_str().expect("asset path").to_owned();
    let asset_id = accepted["asset_id"].as_str().expect("asset_id").to_owned();
    let asset_file = root.join(&asset_rel);
    let meta_file = regia_asset::meta_path_for(&asset_file);
    assert!(asset_file.is_file(), "published PNG must exist");
    assert!(meta_file.is_file(), "published .meta must exist");
    let original_png = std::fs::read(&asset_file).expect("read published png");

    // Global undo stack must hold exactly one command for accept with touched asset details.
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    let history = world.resource::<UndoStack>().history();
    assert_eq!(history.len(), 1);
    assert!(history[0].description.contains("cobble"));
    assert!(
        history[0]
            .touched
            .iter()
            .any(|t| t.asset.as_deref() == Some(asset_rel.as_str())),
        "undo entry must report touched asset path: {:?}",
        history[0].touched
    );

    // ContentIndex was invalidated, AssetImported emitted, and NotificationCenter notified.
    world.resource_mut::<ContentIndex>().ensure(Some(&root));
    assert!(
        world
            .resource::<ContentIndex>()
            .assets()
            .iter()
            .any(|a| a.0 == asset_rel),
        "accept must invalidate ContentIndex so the new asset appears on ensure()"
    );
    let (events, _) = world
        .resource_mut::<EditorEventBus>()
        .poll(event_sub, 16)
        .expect("event subscription");
    let imported = events
        .iter()
        .any(|e| matches!(&e.event, EditorEvent::AssetImported { path } if path == &asset_rel));
    assert!(imported, "accept must emit EditorEvent::AssetImported");
    assert!(
        world
            .resource::<Notifications>()
            .latest("generative_asset")
            .is_some(),
        "accept must post a NotificationCenter notice"
    );

    // Undo removes the published asset, its .meta and the now-empty folder.
    assert!(regia_editor::command::undo_world(&mut world));
    assert!(!asset_file.exists(), "undo must remove published PNG");
    assert!(!meta_file.exists(), "undo must remove published .meta");
    assert!(
        !root.join("assets/generated/cobble").exists(),
        "undo must remove empty generated folder"
    );
    world.resource_mut::<ContentIndex>().ensure(Some(&root));
    assert!(
        !world
            .resource::<ContentIndex>()
            .assets()
            .iter()
            .any(|a| a.0 == asset_rel),
        "undo must invalidate ContentIndex"
    );
    let (events, _) = world
        .resource_mut::<EditorEventBus>()
        .poll(event_sub, 16)
        .expect("event subscription");
    let deleted = events
        .iter()
        .any(|e| matches!(&e.event, EditorEvent::AssetDeleted { path } if path == &asset_rel));
    assert!(deleted, "undo must emit EditorEvent::AssetDeleted");

    // Redo restores the exact bytes and the exact AssetId.
    assert!(regia_editor::command::redo_world(&mut world));
    assert_eq!(
        std::fs::read(&asset_file).expect("read restored png"),
        original_png
    );
    let restored_meta =
        regia_asset::MetaSidecar::from_ron(&std::fs::read(&meta_file).expect("read restored meta"))
            .expect("parse restored meta");
    assert_eq!(restored_meta.id.to_string(), asset_id);

    // Foreign user files inside the folder are preserved when undoing.
    let user_note = root.join("assets/generated/cobble/notes.txt");
    std::fs::write(&user_note, b"keep my notes").expect("write user note");
    assert!(regia_editor::command::undo_world(&mut world));
    assert!(!asset_file.exists());
    assert!(!meta_file.exists());
    assert_eq!(
        std::fs::read(&user_note).expect("user note preserved"),
        b"keep my notes"
    );
}

#[test]
fn generative_non_document_actions_stay_off_undo_stack() {
    let root = regia_test_utils::TempDir::new("gen_no_undo");
    let mut world = setup_world(&root);

    configure_default(&mut world);
    call_gen(&mut world, json!({"action": "open"})).expect("open");
    call_gen(&mut world, json!({"action": "providers"})).expect("providers");
    call_gen(&mut world, json!({"action": "history"})).expect("history");
    call_gen(&mut world, json!({"action": "start", "prompt": "mossy bark"})).expect("start");
    let _ = world.remove_resource::<PendingReply>();
    call_gen(&mut world, json!({"action": "discard"})).expect("discard");
    call_gen(&mut world, json!({"action": "configure", "clear": true})).expect("clear");
    call_gen(&mut world, json!({"action": "close"})).expect("close");

    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        0,
        "session/view actions must stay off UndoStack"
    );
}

#[test]
fn generative_large_png_validates_off_thread_and_builds_bounded_preview() {
    let root = regia_test_utils::TempDir::new("gen_worker_preview");
    let staging_rel = ".regia/generative/large_600x300.png";
    write_png(&root, staging_rel, 600, 300, [180, 90, 45, 255]);
    let mut world = setup_world(&root);
    configure_default(&mut world);

    call_gen(&mut world, json!({"action": "start", "prompt": "brick wall"})).expect("start");
    let pending = world.remove_resource::<PendingReply>().expect("pending reply");
    assert!(
        pending
            .reply
            .send(Ok(json!({"path": staging_rel, "license": "CC0-1.0"})))
    );

    // First tick receives provider reply and hands the 600x300 PNG off to the background worker.
    regia_editor::generative_asset::tick(&mut world);
    let mid = call_gen(&mut world, json!({})).expect("status during or after worker");
    assert!(
        mid["phase"] == "validating" || mid["phase"] == "staged",
        "unexpected phase: {mid}"
    );

    let staged = poll_until_not_pending(&mut world);
    assert_eq!(staged["state"], "staged");
    assert_eq!(staged["phase"], "staged");
    assert_eq!(staged["asset"]["width"], 600);
    assert_eq!(staged["asset"]["height"], 300);
    assert_eq!(staged["asset"]["preview_width"], 512);
    assert_eq!(staged["asset"]["preview_height"], 256);
}

#[test]
fn generative_discard_cancels_in_flight_validation_without_staging() {
    let root = regia_test_utils::TempDir::new("gen_cancel_worker");
    let staging_rel = ".regia/generative/cancel_640x640.png";
    write_png(&root, staging_rel, 640, 640, [10, 200, 30, 255]);
    let mut world = setup_world(&root);
    configure_default(&mut world);

    call_gen(&mut world, json!({"action": "start", "prompt": "cancel me"})).expect("start");
    let pending = world.remove_resource::<PendingReply>().expect("pending reply");
    assert!(
        pending
            .reply
            .send(Ok(json!({"path": staging_rel, "license": "CC0-1.0"})))
    );

    regia_editor::generative_asset::tick(&mut world);
    let discarded = call_gen(&mut world, json!({"action": "discard"})).expect("discard");
    assert_eq!(discarded["state"], "idle");
    assert_eq!(discarded["phase"], "idle");

    for _ in 0..200 {
        regia_editor::generative_asset::tick(&mut world);
        std::thread::yield_now();
    }
    let after = call_gen(&mut world, json!({})).expect("status after discard");
    assert_eq!(
        after["state"], "idle",
        "canceled validation must not stage: {after}"
    );
}

#[test]
fn generative_history_records_outcomes_without_prompt_text_and_clears_on_project_change() {
    let root = regia_test_utils::TempDir::new("gen_history");
    let staging_rel = ".regia/generative/hist.png";
    write_png(&root, staging_rel, 4, 4, [255, 0, 128, 255]);
    let mut world = setup_world(&root);
    configure_default(&mut world);

    let secret_prompt = "secret prompt text that must never persist";

    // 1. Accepted run.
    call_gen(
        &mut world,
        json!({"action": "start", "prompt": secret_prompt, "seed": 1}),
    )
    .expect("start 1");
    let p1 = world.remove_resource::<PendingReply>().expect("p1");
    assert!(
        p1.reply
            .send(Ok(json!({"path": staging_rel, "license": "CC0-1.0"})))
    );
    let _ = poll_until_not_pending(&mut world);
    call_gen(
        &mut world,
        json!({"action": "accept", "name": "hist_ok", "confirm": true}),
    )
    .expect("accept 1");

    // 2. Discarded run.
    call_gen(
        &mut world,
        json!({"action": "start", "prompt": secret_prompt, "seed": 2}),
    )
    .expect("start 2");
    let _p2 = world.remove_resource::<PendingReply>().expect("p2");
    call_gen(&mut world, json!({"action": "discard"})).expect("discard 2");

    // 3. Failed run (corrupt output).
    call_gen(
        &mut world,
        json!({"action": "start", "prompt": secret_prompt, "seed": 3}),
    )
    .expect("start 3");
    let p3 = world.remove_resource::<PendingReply>().expect("p3");
    assert!(
        p3.reply
            .send(Ok(json!({"path": "../escape.png", "license": "CC0-1.0"})))
    );
    let failed = poll_until_not_pending(&mut world);
    assert_eq!(failed["state"], "failed");

    let status = call_gen(&mut world, json!({})).expect("status");
    assert_eq!(status["history_count"], 3);

    let history = call_gen(&mut world, json!({"action": "history"})).expect("history");
    assert_eq!(history["count"], 3);
    let entries = history["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["outcome"], "accepted");
    assert_eq!(entries[0]["asset_path"], "assets/generated/hist_ok/hist_ok.png");
    assert_eq!(entries[1]["outcome"], "discarded");
    assert_eq!(entries[2]["outcome"], "failed");
    assert_eq!(entries[2]["error_code"], "generative_bad_path");
    assert!(
        !history.to_string().contains(secret_prompt),
        "history must never expose prompt text"
    );

    // Switching projects drops session history as well as provider configuration.
    let other = regia_test_utils::TempDir::new("gen_history_other");
    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(other.to_path_buf());
    regia_editor::generative_asset::tick(&mut world);
    let cleared = call_gen(&mut world, json!({"action": "history"})).expect("cleared history");
    assert_eq!(cleared["count"], 0);
}

#[test]
fn generative_providers_discovers_tools_and_window_opens_from_palette_and_agent() {
    let root = regia_test_utils::TempDir::new("gen_providers_window");
    let tools_dir = root.join(".regia/tools");
    std::fs::create_dir_all(&tools_dir).expect("tools dir");
    std::fs::write(
        tools_dir.join("texture_gen.tool.toml"),
        r#"
format = 1
id = "texture_gen"
name = "Local Texture Generator"

[launch]
program = "echo"

[[provides]]
name = "texture.generate"
description = "Generate a static PNG texture from a prompt."
permission = "assets"
"#,
    )
    .expect("write tool manifest");

    let mut world = setup_world(&root);

    let providers = call_gen(&mut world, json!({"action": "providers"})).expect("providers");
    let list = providers["providers"].as_array().expect("providers array");
    let found = list
        .iter()
        .find(|t| t["id"] == "texture_gen")
        .unwrap_or_else(|| panic!("expected texture_gen in providers: {providers}"));
    assert_eq!(found["title"], "Local Texture Generator");
    assert_eq!(found["running"], false);
    assert!(
        found["methods"]
            .as_array()
            .expect("methods")
            .iter()
            .any(|m| m["name"] == "texture.generate")
    );

    // Agent open / close toggles window state.
    assert_eq!(
        call_gen(&mut world, json!({})).expect("status")["window_open"],
        false
    );
    let opened = call_gen(&mut world, json!({"action": "open"})).expect("open");
    assert_eq!(opened["window_open"], true);
    let closed = call_gen(&mut world, json!({"action": "close"})).expect("close");
    assert_eq!(closed["window_open"], false);

    // Command Palette opens the same Generative assets window.
    let status_line = regia_editor::command_palette::run(&mut world, "window.generative_assets")
        .expect("window.generative_assets palette command must exist");
    assert!(!status_line.is_empty());
    assert_eq!(
        call_gen(&mut world, json!({})).expect("status")["window_open"],
        true
    );

    // Tools menu lists Generative assets…
    let menu_items = regia_editor::menus::menu_tree();
    assert!(
        menu_items
            .iter()
            .any(|item| item.menu == "Tools" && item.action.id == "window.generative_assets"),
        "Tools menu must list window.generative_assets"
    );
}

#[test]
fn generative_window_guards_two_pass_actions_and_requests_repaint_on_start() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = regia_test_utils::TempDir::new("gen_window_two_pass");
    let staging_rel = ".regia/generative/two_pass.png";
    write_png(&root, staging_rel, 2, 2, [20, 40, 60, 255]);

    #[derive(Resource)]
    struct ImmediateProvider {
        calls: Arc<AtomicUsize>,
        staging_rel: String,
    }

    fn immediate_provider(
        world: &mut World,
        _params: &Value,
        reply: DeferredReply,
    ) -> Result<(), regia_agent::protocol::RpcError> {
        let provider = world.resource::<ImmediateProvider>();
        provider.calls.fetch_add(1, Ordering::Relaxed);
        let rel = provider.staging_rel.clone();
        assert!(reply.send(Ok(json!({"path": rel, "license": "CC0-1.0"}))));
        Ok(())
    }

    let mut world = setup_world(&root);
    let calls = Arc::new(AtomicUsize::new(0));
    world.insert_resource(ImmediateProvider {
        calls: Arc::clone(&calls),
        staging_rel: staging_rel.to_owned(),
    });
    let (schema, _) = regia_editor::tools::agent::deferred_methods()
        .into_iter()
        .find(|(s, _)| s.name == "editor.tool_call")
        .expect("editor.tool_call schema");
    world
        .resource_mut::<AgentExtension>()
        .register_deferred(schema, immediate_provider);

    configure_default(&mut world);
    let mut win = regia_editor::generative_asset::GenerativeWindowState::default();
    win.open = true;
    win.prompt = "slate tiles".into();
    world.insert_resource(win);

    fn walk_texts(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk_texts(s, out)),
            egui::Shape::Text(text) => out.push((
                text.galley.text().to_string(),
                shape.visual_bounding_rect().center(),
            )),
            _ => {}
        }
    }

    let ctx = egui::Context::default();
    let run_frame = |world: &mut World, events: Vec<egui::Event>, second_pass: bool| {
        let mut passes = 0usize;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 900.0),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw, |ui| {
            passes += 1;
            if second_pass && ui.ctx().current_pass_index() == 0 {
                ui.ctx().request_discard("test: rerun window in this frame");
            }
            regia_editor::generative_asset::show_window(ui.ctx(), world);
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk_texts(&clipped.shape, &mut texts);
        }
        let repaint_delay = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(std::time::Duration::MAX, |v| v.repaint_delay);
        (passes, texts, repaint_delay)
    };

    // Warm up layout across two frames so button geometry settles.
    run_frame(&mut world, Vec::new(), false);
    let (_, texts, _) = run_frame(&mut world, Vec::new(), false);
    let btn_pos = texts
        .iter()
        .find(|(t, _)| t == "Generate texture")
        .map(|(_, p)| *p)
        .unwrap_or_else(|| panic!("Generate texture button not found in {texts:?}"));

    // Press the button on one frame, then release it on a two-pass frame.
    run_frame(
        &mut world,
        vec![
            egui::Event::PointerMoved(btn_pos),
            egui::Event::PointerButton {
                pos: btn_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        false,
    );
    let (passes, _, repaint_delay) = run_frame(
        &mut world,
        vec![egui::Event::PointerButton {
            pos: btn_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        true,
    );

    assert_eq!(passes, 2, "test frame must run two egui passes");
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "provider must be invoked at most once on a two-pass click frame"
    );
    assert_eq!(
        world
            .resource::<regia_editor::generative_asset::GenerativeSession>()
            .phase(),
        regia_editor::generative_asset::GenerativePhase::WaitingProvider,
        "pass 1 of the same frame must not re-tick and consume the reply mid-frame"
    );
    assert!(
        repaint_delay <= std::time::Duration::from_millis(100),
        "starting a request must schedule a repaint immediately (got {repaint_delay:?})"
    );

    // Next frame polls once and stages the texture cleanly.
    run_frame(&mut world, Vec::new(), false);
    assert_eq!(
        world
            .resource::<regia_editor::generative_asset::GenerativeSession>()
            .phase(),
        regia_editor::generative_asset::GenerativePhase::Staged
    );
}

#[test]
fn generative_build_preview_rejects_mismatched_buffer_length() {
    let short_small = regia_editor::generative_asset::build_preview(&[1, 2, 3], 4, 4);
    assert_eq!(short_small.width, 0);
    assert_eq!(short_small.height, 0);
    assert!(short_small.rgba.is_empty());

    let oversized_small = regia_editor::generative_asset::build_preview(&[7u8; 100], 4, 4);
    assert_eq!(oversized_small.width, 4);
    assert_eq!(oversized_small.height, 4);
    assert_eq!(
        oversized_small.rgba.len(),
        4 * 4 * 4,
        "build_preview must cap output bytes to width * height * 4"
    );

    let short_large = regia_editor::generative_asset::build_preview(&[0u8; 16], 1024, 1024);
    assert_eq!(short_large.width, 0);
    assert_eq!(short_large.height, 0);
    assert!(short_large.rgba.is_empty());
}

#[test]
fn generative_undo_redo_refuses_cross_project_and_overwrite_clashes() {
    let root_a = regia_test_utils::TempDir::new("gen_undo_proj_a");
    let root_b = regia_test_utils::TempDir::new("gen_undo_proj_b");
    let staging_rel = ".regia/generative/cross.png";
    write_png(&root_a, staging_rel, 2, 2, [90, 120, 150, 255]);
    let mut world = setup_world(&root_a);
    let event_sub = world.resource_mut::<EditorEventBus>().subscribe(vec![]);

    let accept_one = |world: &mut World, name: &str| {
        configure_default(world);
        call_gen(world, json!({"action": "start", "prompt": name})).expect("start");
        let pending = world.remove_resource::<PendingReply>().expect("pending");
        assert!(
            pending
                .reply
                .send(Ok(json!({"path": staging_rel, "license": "CC0-1.0"})))
        );
        let staged = poll_until_not_pending(world);
        assert_eq!(staged["state"], "staged");
        call_gen(world, json!({"action": "accept", "name": name, "confirm": true})).expect("accept")
    };

    // 1. Cross-project undo must refuse without touching project A or emitting into project B.
    let accepted_a = accept_one(&mut world, "cobble");
    let asset_a = root_a.join(accepted_a["path"].as_str().expect("path"));
    let meta_a = regia_asset::meta_path_for(&asset_a);
    let _ = world.resource_mut::<EditorEventBus>().poll(event_sub, 32);

    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(root_b.to_path_buf());
    assert!(regia_editor::command::undo_world(&mut world));
    assert!(
        asset_a.is_file(),
        "cross-project undo must not delete project A's published PNG"
    );
    assert!(
        meta_a.is_file(),
        "cross-project undo must not delete project A's published .meta"
    );
    let (events, _) = world
        .resource_mut::<EditorEventBus>()
        .poll(event_sub, 32)
        .expect("event poll");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, EditorEvent::AssetDeleted { .. })),
        "cross-project undo must not emit AssetDeleted into project B"
    );

    // 2. Cross-project redo must refuse without recreating files in project A.
    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(root_a.to_path_buf());
    world.insert_resource(UndoStack::new());
    let accepted_b = accept_one(&mut world, "brick");
    let asset_b = root_a.join(accepted_b["path"].as_str().expect("path"));
    assert!(regia_editor::command::undo_world(&mut world));
    assert!(!asset_b.exists());
    let _ = world.resource_mut::<EditorEventBus>().poll(event_sub, 32);

    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(root_b.to_path_buf());
    assert!(regia_editor::command::redo_world(&mut world));
    assert!(
        !asset_b.exists(),
        "cross-project redo must not recreate project A's files"
    );
    let (events, _) = world
        .resource_mut::<EditorEventBus>()
        .poll(event_sub, 32)
        .expect("event poll");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.event, EditorEvent::AssetImported { .. })),
        "cross-project redo must not emit AssetImported into project B"
    );

    // 3. Redo blocked by a new user file must keep the user file intact across redo and undo.
    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(root_a.to_path_buf());
    world.insert_resource(UndoStack::new());
    let accepted_c = accept_one(&mut world, "slate");
    let asset_c = root_a.join(accepted_c["path"].as_str().expect("path"));
    assert!(regia_editor::command::undo_world(&mut world));
    assert!(!asset_c.exists());
    std::fs::create_dir_all(asset_c.parent().expect("parent")).expect("recreate dir");
    std::fs::write(&asset_c, b"user replacement").expect("write user replacement");

    assert!(regia_editor::command::redo_world(&mut world));
    assert_eq!(
        std::fs::read(&asset_c).expect("read user replacement"),
        b"user replacement",
        "redo must refuse to overwrite an existing file"
    );
    assert!(regia_editor::command::undo_world(&mut world));
    assert_eq!(
        std::fs::read(&asset_c).expect("read user replacement after undo"),
        b"user replacement",
        "undo after a blocked redo must not remove the user file"
    );
}

#[test]
fn generative_command_palette_records_window_in_recent_commands() {
    let root = regia_test_utils::TempDir::new("gen_palette_recent");
    let mut world = setup_world(&root);
    let status = regia_editor::command_palette::run(&mut world, "window.generative_assets");
    assert_eq!(status.as_deref(), Some("Generative assets"));
    let first = world
        .get_resource::<regia_editor::command_palette::CommandPalette>()
        .and_then(|palette| palette.rank("").into_iter().next())
        .map(|row| row.def.id);
    assert_eq!(
        first,
        Some("window.generative_assets"),
        "running window.generative_assets must record it in CommandPalette recent history"
    );
}

// ---------------------------------------------------------------------------
// Window review UI: provider picker, review confirmation, digest copy, zoom,
// virtualized history with reveal, localized recovery text, AccessKit and Tab.
// ---------------------------------------------------------------------------

use egui::accesskit::{Node, NodeId, Role, TreeUpdate};
use regia_editor::generative_asset::{GenerativePhase, GenerativeSession, GenerativeWindowState};

const PROVIDER_MANIFEST: &str = r#"
format = 1
id = "texture_gen"
name = "Local Texture Generator"

[launch]
program = "echo"

[[provides]]
name = "texture.generate"
description = "Generate a static PNG texture from a prompt."
permission = "assets"
"#;

fn ui_world(name: &str) -> (regia_test_utils::TempDir, World) {
    let root = regia_test_utils::TempDir::new(name);
    let tools_dir = root.join(".regia/tools");
    std::fs::create_dir_all(&tools_dir).expect("tools dir");
    std::fs::write(tools_dir.join("texture_gen.tool.toml"), PROVIDER_MANIFEST).expect("manifest");
    let mut world = setup_world(&root);
    world.init_resource::<regia_editor::asset_panels::AssetPanels>();
    let mut form = GenerativeWindowState::default();
    form.open = true;
    form.prompt = "slate tiles".into();
    world.insert_resource(form);
    (root, world)
}

struct UiFrame {
    update: TreeUpdate,
    shapes: Vec<egui::epaint::ClippedShape>,
    texts: Vec<(String, egui::Rect)>,
    copied: Vec<String>,
}

impl UiFrame {
    fn node_named(&self, name: &str) -> Option<&Node> {
        self.update
            .nodes
            .iter()
            .map(|(_, node)| node)
            .find(|node| node.label() == Some(name))
    }

    fn text_starting(&self, prefix: &str) -> Option<egui::Pos2> {
        self.texts
            .iter()
            .find(|(text, _)| text.starts_with(prefix))
            .map(|(_, rect)| rect.center())
    }
}

struct WindowHarness {
    ctx: egui::Context,
    scale: f32,
    physical_size: egui::Vec2,
    time: f64,
}

impl WindowHarness {
    fn new(scale: f32) -> Self {
        Self::with_viewport(scale, egui::vec2(1600.0, 2400.0))
    }

    fn with_viewport(scale: f32, physical_size: egui::Vec2) -> Self {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        ctx.set_zoom_factor(scale);
        Self {
            ctx,
            scale,
            physical_size,
            time: 0.0,
        }
    }

    fn frame(&mut self, world: &mut World, events: Vec<egui::Event>) -> UiFrame {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
                egui::Shape::Text(text) => {
                    out.push((text.galley.text().to_string(), text.visual_bounding_rect()));
                }
                _ => {}
            }
        }
        self.time += 0.05;
        // The windowed host hands egui its surface in points: physical pixels / ui_scale.
        let size = self.physical_size / self.scale;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            time: Some(self.time),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(raw, |ui| {
            regia_editor::generative_asset::show_window(ui.ctx(), world);
        });
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        let copied = output
            .platform_output
            .commands
            .iter()
            .filter_map(|command| match command {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        UiFrame {
            update: output.platform_output.accesskit_update.expect("accesskit is on"),
            shapes: output.shapes,
            texts,
            copied,
        }
    }

    /// Settles layout over a few frames and returns the last one.
    fn settle(&mut self, world: &mut World) -> UiFrame {
        self.frame(world, Vec::new());
        self.frame(world, Vec::new());
        self.frame(world, Vec::new())
    }

    /// Clicks the first drawn text starting with `prefix` and returns the release frame.
    fn click(&mut self, world: &mut World, prefix: &str) -> UiFrame {
        let frame = self.settle(world);
        let pos = frame.text_starting(prefix).unwrap_or_else(|| {
            let drawn: Vec<&String> = frame.texts.iter().map(|(t, _)| t).collect();
            panic!("`{prefix}` is not drawn: {drawn:?}")
        });
        self.click_at(world, pos)
    }

    /// Clicks a specific screen position and returns the release frame.
    fn click_at(&mut self, world: &mut World, pos: egui::Pos2) -> UiFrame {
        self.frame(
            world,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        self.frame(
            world,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        )
    }

    /// Presses Tab `count` times and returns the names of the nodes that held focus.
    fn tab_through(&mut self, world: &mut World, count: usize) -> Vec<String> {
        let mut reached = Vec::new();
        for _ in 0..count {
            let events = [true, false]
                .into_iter()
                .map(|pressed| egui::Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect();
            self.frame(world, events);
            let frame = self.frame(world, Vec::new());
            let focus: NodeId = frame.update.focus;
            if let Some((_, node)) = frame.update.nodes.iter().find(|(id, _)| *id == focus)
                && let Some(label) = node.label()
            {
                reached.push(label.to_owned());
            }
        }
        reached
    }
}

fn send_png(world: &mut World, root: &Path, rel: &str, size: u32, pixel: [u8; 4]) {
    write_png(root, rel, size, size, pixel);
    let pending = world.remove_resource::<PendingReply>().expect("pending reply");
    assert!(pending.reply.send(Ok(json!({"path": rel, "license": "CC0-1.0"}))));
    let _ = poll_until_not_pending(world);
}

fn send_failure(world: &mut World) {
    let pending = world.remove_resource::<PendingReply>().expect("pending reply");
    assert!(pending.reply.send(Err(regia_agent::protocol::RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        "provider_down",
        "provider is offline",
        "",
    ))));
    let _ = poll_until_not_pending(world);
}

fn phase(world: &World) -> GenerativePhase {
    world.resource::<GenerativeSession>().phase()
}

fn assert_accessible(frame: &UiFrame, state: &str, scale: f32) {
    let names = regia_editor::a11y_audit::widget_names(&frame.update);
    assert_eq!(
        regia_editor::a11y_audit::unnamed_widgets(&frame.update),
        Vec::<String>::new(),
        "{state} at ui_scale {scale}: every control has a spoken name: {names:?}"
    );
    let clipped = regia_editor::a11y_audit::clipped_text(&frame.shapes, 1.0);
    assert!(
        clipped.is_empty(),
        "{state} at ui_scale {scale}: no clipped text: {clipped:?}"
    );
}

/// Every enabled control of `frame` (interactive roles) is reached by Tab.
fn assert_tab_reaches_every_enabled_control(frame: &UiFrame, reached: &[String], state: &str) {
    for (_, node) in &frame.update.nodes {
        let interactive = matches!(
            node.role(),
            Role::Button
                | Role::CheckBox
                | Role::TextInput
                | Role::MultilineTextInput
                | Role::SpinButton
                | Role::ComboBox
        );
        if !interactive || node.is_disabled() {
            continue;
        }
        let name = node.label().unwrap_or_default();
        // The window's own title-bar close glyph is reached by pointer and Escape-free egui
        // chrome; the window body is what this check covers.
        if name == "Close window" || name.is_empty() {
            continue;
        }
        assert!(
            reached.iter().any(|r| r == name),
            "{state}: Tab never reached `{name}` ({:?}); reached {reached:?}",
            node.role()
        );
    }
}

#[test]
fn generative_window_states_are_named_unclipped_and_keyboard_reachable() {
    for scale in [1.0_f32, 1.5, 2.0] {
        let (root, mut world) = ui_world(&format!("gen_ui_states_{}", (scale * 10.0) as u32));
        let mut ui = WindowHarness::new(scale);

        // Idle, unconfigured: the picker lists the discovered tool.
        let idle = ui.settle(&mut world);
        assert_accessible(&idle, "idle", scale);
        assert!(
            idle.node_named("Discovered provider").is_some(),
            "the provider picker is named: {:?}",
            regia_editor::a11y_audit::widget_names(&idle.update)
        );

        // Waiting on the provider.
        configure_default(&mut world);
        call_gen(&mut world, json!({"action": "start", "prompt": "slate"})).expect("start");
        let waiting = ui.settle(&mut world);
        assert_eq!(phase(&world), GenerativePhase::WaitingProvider);
        assert_accessible(&waiting, "waiting", scale);

        // Failed: a localized recovery line, still named and unclipped.
        send_failure(&mut world);
        let failed = ui.settle(&mut world);
        assert_eq!(phase(&world), GenerativePhase::Failed);
        assert_accessible(&failed, "failed", scale);

        // Staged with a preview: review controls are named and reachable by Tab.
        call_gen(&mut world, json!({"action": "start", "prompt": "slate"})).expect("restart");
        send_png(
            &mut world,
            &root,
            ".regia/generative/ui_a.png",
            64,
            [90, 90, 100, 255],
        );
        let staged = ui.settle(&mut world);
        assert_eq!(phase(&world), GenerativePhase::Staged);
        assert_accessible(&staged, "staged", scale);
        for want in [
            "I reviewed this image and its rights",
            "Copy digest",
            "1:1 pixels",
            "New asset name",
            "Accept as new asset",
        ] {
            assert!(
                staged.node_named(want).is_some(),
                "staged: `{want}` is named: {:?}",
                regia_editor::a11y_audit::widget_names(&staged.update)
            );
        }
        world.resource_mut::<GenerativeWindowState>().name = "slate".into();
        let named = ui.settle(&mut world);
        assert!(
            named
                .node_named("Accept as new asset")
                .is_some_and(Node::is_disabled),
            "Accept waits for the review checkbox"
        );
        let reached = ui.tab_through(&mut world, 48);
        let after_tab = ui.settle(&mut world);
        assert_tab_reaches_every_enabled_control(&after_tab, &reached, "staged");
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            0,
            "drawing, focus and Tab stay off the undo stack"
        );

        // Populated history: accepted, discarded and failed rows, newest first.
        call_gen(
            &mut world,
            json!({"action": "accept", "name": "slate", "confirm": true}),
        )
        .expect("accept");
        call_gen(&mut world, json!({"action": "start", "prompt": "slate"})).expect("start 3");
        call_gen(&mut world, json!({"action": "discard"})).expect("discard");
        let _ = world.remove_resource::<PendingReply>();
        let history = ui.settle(&mut world);
        assert_accessible(&history, "history", scale);
        assert!(
            history.node_named("Reveal in Content Browser").is_some(),
            "the accepted row offers reveal: {:?}",
            regia_editor::a11y_audit::widget_names(&history.update)
        );
        let reached = ui.tab_through(&mut world, 48);
        let after_tab = ui.settle(&mut world);
        assert_tab_reaches_every_enabled_control(&after_tab, &reached, "history");
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            1,
            "only accept is a document edit"
        );
    }
}

#[test]
fn generative_window_picker_review_copy_and_reveal_are_view_state() {
    let (root, mut world) = ui_world("gen_ui_interaction");
    let mut ui = WindowHarness::new(1.0);

    // Provider picker fills tool and method from discovery.
    ui.click(&mut world, "Choose a provider tool");
    ui.click(&mut world, "Local Texture Generator — texture.generate");
    {
        let form = world.resource::<GenerativeWindowState>();
        assert_eq!(form.tool, "texture_gen");
        assert_eq!(form.method, "texture.generate");
    }
    // The chosen tool is not running: the window offers the Tools panel.
    ui.click(&mut world, "Open Tools panel");
    {
        let host = world.resource::<regia_editor::tools::host::ToolHost>();
        assert_eq!(host.selected.as_deref(), Some("texture_gen"));
        assert!(host.focus_panel);
    }
    world.resource_mut::<GenerativeWindowState>().model = "user-model".into();
    ui.click(&mut world, "Configure");
    let status = call_gen(&mut world, json!({})).expect("status");
    assert_eq!(status["provider"]["tool"], "texture_gen", "{status}");

    // Stage a result; Accept stays disabled until the review box is checked.
    ui.click(&mut world, "Generate texture");
    send_png(
        &mut world,
        &root,
        ".regia/generative/ui_b.png",
        16,
        [10, 120, 30, 255],
    );
    let staged = ui.settle(&mut world);
    assert_eq!(phase(&world), GenerativePhase::Staged);
    assert!(
        staged
            .node_named("Accept as new asset")
            .is_some_and(Node::is_disabled)
    );
    world.resource_mut::<GenerativeWindowState>().name = "moss".into();
    ui.click(&mut world, "I reviewed this image and its rights");
    let reviewed = ui.settle(&mut world);
    assert!(
        reviewed
            .node_named("Accept as new asset")
            .is_some_and(|node| !node.is_disabled()),
        "checking the review box enables Accept"
    );

    // Copy digest puts the full digest on the clipboard; the 1:1 toggle is view state.
    let digest = call_gen(&mut world, json!({})).expect("status")["asset"]["digest"]
        .as_str()
        .expect("digest")
        .to_owned();
    let copied = ui.click(&mut world, "Copy digest");
    assert_eq!(copied.copied, vec![digest.clone()]);
    ui.click(&mut world, "1:1 pixels");
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        0,
        "picker, Tools jump, review box, copy and zoom stay off the undo stack"
    );

    // Accept is the one document edit.
    ui.click(&mut world, "Accept as new asset");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    assert_eq!(phase(&world), GenerativePhase::Idle);

    // Reveal from the history row selects the published asset in the Content Browser.
    ui.click(&mut world, "Reveal in Content Browser");
    let revealed = world
        .resource_mut::<regia_editor::asset_panels::AssetPanels>()
        .take_selected();
    assert_eq!(revealed.as_deref(), Some("assets/generated/moss/moss.png"));

    // The agent reveal names the same row by its sequence number.
    let history = call_gen(&mut world, json!({"action": "history"})).expect("history");
    let seq = history["entries"]
        .as_array()
        .and_then(|e| e.iter().find(|row| row["outcome"] == "accepted"))
        .and_then(|row| row["seq"].as_u64())
        .expect("accepted seq");
    let out = call_gen(&mut world, json!({"action": "reveal", "seq": seq})).expect("reveal");
    assert_eq!(out["revealed"], "assets/generated/moss/moss.png", "{out}");
    assert_eq!(
        world
            .resource_mut::<regia_editor::asset_panels::AssetPanels>()
            .take_selected()
            .as_deref(),
        Some("assets/generated/moss/moss.png")
    );
    let missing = call_gen(&mut world, json!({"action": "reveal", "seq": 999})).expect_err("no such row");
    assert_eq!(
        missing.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("generative_not_found")
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        1,
        "reveal is view state"
    );

    // A new staged digest needs a new review.
    ui.click(&mut world, "Generate texture");
    send_png(
        &mut world,
        &root,
        ".regia/generative/ui_c.png",
        16,
        [200, 20, 30, 255],
    );
    let restaged = ui.settle(&mut world);
    assert_eq!(phase(&world), GenerativePhase::Staged);
    assert!(
        restaged
            .node_named("Accept as new asset")
            .is_some_and(Node::is_disabled),
        "the review box clears when the staged digest changes"
    );
}

#[test]
fn generative_window_shows_localized_error_recovery_in_en_and_de() {
    let (_root, mut world) = ui_world("gen_ui_errors");
    let mut ui = WindowHarness::new(1.0);
    configure_default(&mut world);
    call_gen(&mut world, json!({"action": "start", "prompt": "slate"})).expect("start");
    send_failure(&mut world);
    let en = ui.settle(&mut world);
    assert_eq!(phase(&world), GenerativePhase::Failed);
    let labels = regia_editor::a11y_audit::label_names(&en.update);
    assert!(
        labels.iter().any(|l| l
            == "The provider tool reported an error or did not answer in time. Check the tool in the Tools panel, then try again."),
        "en recovery line: {labels:?}"
    );

    regia_editor::l10n::with(|l10n| l10n.set_language("de"));
    let de = ui.settle(&mut world);
    let de_labels = regia_editor::a11y_audit::label_names(&de.update);
    regia_editor::l10n::with(|l10n| l10n.set_language("en"));
    assert!(
        de_labels.iter().any(|l| l
            == "Das Anbieter-Tool hat einen Fehler gemeldet oder nicht rechtzeitig geantwortet. Prüfen Sie das Tool im Tools-Panel und versuchen Sie es dann erneut."),
        "de recovery line: {de_labels:?}"
    );

    // A refused window action shows the same localized recovery, not the raw protocol text.
    call_gen(&mut world, json!({"action": "discard"})).expect("discard");
    {
        let mut form = world.resource_mut::<GenerativeWindowState>();
        form.tool.clear();
        form.method.clear();
        form.model.clear();
    }
    ui.click(&mut world, "Configure");
    let refused = ui.settle(&mut world);
    let labels = regia_editor::a11y_audit::label_names(&refused.update);
    assert!(
        labels.iter().any(|l| l
            == "Check the fields: tool, method and model need 1–128 printable bytes, the prompt 1–4096 bytes, and the name a portable folder name."),
        "bad-params recovery line: {labels:?}"
    );
}

#[test]
fn generative_window_review_unquoted_license_relocalized_refusal_and_secret_silence() {
    let (root, mut world) = ui_world("gen_ui_license_and_refusal");
    let mut ui = WindowHarness::new(1.0);
    configure_default(&mut world);

    // Staged review displays the license label without JSON quotes.
    call_gen(&mut world, json!({"action": "start", "prompt": "slate"})).expect("start");
    send_png(
        &mut world,
        &root,
        ".regia/generative/ui_lic.png",
        32,
        [80, 90, 100, 255],
    );
    let staged = ui.settle(&mut world);
    let staged_labels = regia_editor::a11y_audit::label_names(&staged.update);
    assert!(
        staged_labels.iter().any(|l| l == "Provider license: CC0-1.0"),
        "license label must not carry JSON quotes: {staged_labels:?}"
    );

    // Refused window action shows both the localized recovery line and Error: <code>,
    // re-localizes live on language change, and clears on project switch.
    call_gen(&mut world, json!({"action": "discard"})).expect("discard");
    {
        let mut form = world.resource_mut::<GenerativeWindowState>();
        form.tool.clear();
        form.method.clear();
        form.model.clear();
    }
    ui.click(&mut world, "Configure");
    let refused_en = ui.settle(&mut world);
    let en_labels = regia_editor::a11y_audit::label_names(&refused_en.update);
    assert!(
        en_labels.iter().any(|l| l == "Error: generative_bad_params"),
        "refused action must show its machine error code: {en_labels:?}"
    );

    regia_editor::l10n::with(|l10n| l10n.set_language("de"));
    let refused_de = ui.settle(&mut world);
    let de_labels = regia_editor::a11y_audit::label_names(&refused_de.update);
    regia_editor::l10n::with(|l10n| l10n.set_language("en"));
    assert!(
        de_labels.iter().any(|l| l
            == "Prüfen Sie die Felder: Tool, Methode und Modell brauchen 1–128 druckbare Bytes, der Prompt 1–4096 Bytes und der Name einen portablen Ordnernamen."),
        "refused action recovery must re-localize live when language changes: {de_labels:?}"
    );
    assert!(
        de_labels
            .iter()
            .any(|l| l == "Error: generative_bad_params" || l == "Fehler: generative_bad_params"),
        "refused action keeps its error code across language switch: {de_labels:?}"
    );

    let other_root = regia_test_utils::TempDir::new("gen_ui_other_proj");
    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(other_root.to_path_buf());
    let switched = ui.settle(&mut world);
    let switched_labels = regia_editor::a11y_audit::label_names(&switched.update);
    assert!(
        !switched_labels
            .iter()
            .any(|l| l.contains("generative_bad_params")),
        "project switch must clear stale window refusal errors: {switched_labels:?}"
    );

    // Provider error payloads carrying secrets never appear in UI, AccessKit, notices or history.
    world
        .resource_mut::<regia_editor::agent_ext::EditorProject>()
        .root = Some(root.to_path_buf());
    configure_default(&mut world);
    call_gen(&mut world, json!({"action": "start", "prompt": "secret prompt"})).expect("start");
    let pending = world.remove_resource::<PendingReply>().expect("pending reply");
    let secret = format!("{}{}", "sk-", "secret-do-not-echo-98765");
    assert!(pending.reply.send(Err(regia_agent::protocol::RpcError::new(
        regia_agent::protocol::INVALID_PARAMS,
        "provider_auth_error",
        format!("Bearer {secret} rejected"),
        format!("API_KEY={secret}"),
    ))));
    let _ = poll_until_not_pending(&mut world);
    let failed = ui.settle(&mut world);
    for (text, _) in &failed.texts {
        assert!(!text.contains(&secret), "secret leaked into drawn text: {text}");
    }
    for label in regia_editor::a11y_audit::label_names(&failed.update) {
        assert!(!label.contains(&secret), "secret leaked into AccessKit: {label}");
    }
    let history = call_gen(&mut world, json!({"action": "history"})).expect("history");
    assert!(
        !history.to_string().contains(&secret),
        "secret leaked into history: {history}"
    );
    if let Some(center) = world.get_resource::<Notifications>() {
        for notice in center.history() {
            assert!(
                !notice.text.contains(&secret),
                "secret leaked into Notifications: {}",
                notice.text
            );
        }
    }
}

#[test]
fn generative_window_narrow_preview_clamp_actual_pixels_and_multi_row_reveal() {
    fn preview_rects(shape: &egui::Shape, out: &mut Vec<egui::Rect>) {
        match shape {
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| preview_rects(s, out)),
            egui::Shape::Rect(rect) if matches!(rect.fill_texture_id(), egui::TextureId::Managed(id) if id > 0) =>
            {
                out.push(shape.visual_bounding_rect());
            }
            egui::Shape::Mesh(mesh) if matches!(mesh.texture_id, egui::TextureId::Managed(id) if id > 0) => {
                out.push(shape.visual_bounding_rect());
            }
            _ => {}
        }
    }

    let (root, mut world) = ui_world("gen_ui_narrow_and_multi");
    configure_default(&mut world);

    // Narrow viewport (300 pt wide -> body_width = 252 pt < preview_extent 288 pt).
    let mut narrow = WindowHarness::with_viewport(1.0, egui::vec2(300.0, 1200.0));
    call_gen(&mut world, json!({"action": "start", "prompt": "wide tiles"})).expect("start");
    send_png(
        &mut world,
        &root,
        ".regia/generative/ui_512.png",
        512,
        [40, 110, 180, 255],
    );
    let frame = narrow.settle(&mut world);
    let mut rects = Vec::new();
    for clipped in &frame.shapes {
        preview_rects(&clipped.shape, &mut rects);
    }
    assert!(!rects.is_empty(), "expected preview image shape to be drawn");
    let max_preview_width = rects.iter().map(egui::Rect::width).fold(0.0_f32, f32::max);
    assert!(
        max_preview_width <= 252.5,
        "fitted preview width ({max_preview_width}) must stay within narrow window body width (252)"
    );

    // 1:1 pixels toggle flips the checkbox state and stays off the undo stack.
    narrow.click(&mut world, "1:1 pixels");
    let actual = narrow.settle(&mut world);
    assert_eq!(
        actual.node_named("1:1 pixels").and_then(Node::toggled),
        Some(egui::accesskit::Toggled::True),
        "clicking 1:1 pixels must toggle the checkbox on"
    );
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);

    // Multiple accepted rows in newest-first order reveal their own distinct assets.
    let mut ui = WindowHarness::new(1.0);
    call_gen(
        &mut world,
        json!({"action": "accept", "name": "moss", "confirm": true}),
    )
    .expect("accept moss");
    call_gen(&mut world, json!({"action": "start", "prompt": "brick"})).expect("start 2");
    send_png(
        &mut world,
        &root,
        ".regia/generative/ui_brick.png",
        32,
        [180, 60, 40, 255],
    );
    call_gen(
        &mut world,
        json!({"action": "accept", "name": "brick", "confirm": true}),
    )
    .expect("accept brick");

    let multi = ui.settle(&mut world);
    let reveal_nodes: Vec<NodeId> = multi
        .update
        .nodes
        .iter()
        .filter(|(_, node)| node.label() == Some("Reveal in Content Browser"))
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        reveal_nodes.len(),
        2,
        "expected two Reveal buttons for two accepted rows"
    );
    assert_ne!(reveal_nodes[0], reveal_nodes[1]);

    let mut reveal_positions: Vec<egui::Pos2> = multi
        .texts
        .iter()
        .filter(|(text, _)| text == "Reveal in Content Browser")
        .map(|(_, rect)| rect.center())
        .collect();
    reveal_positions.sort_by(|a, b| a.y.total_cmp(&b.y));
    assert_eq!(reveal_positions.len(), 2);

    // Top row is newest (#2 brick); bottom row is older (#1 moss).
    ui.click_at(&mut world, reveal_positions[1]);
    assert_eq!(
        world
            .resource_mut::<regia_editor::asset_panels::AssetPanels>()
            .take_selected()
            .as_deref(),
        Some("assets/generated/moss/moss.png")
    );
    ui.click_at(&mut world, reveal_positions[0]);
    assert_eq!(
        world
            .resource_mut::<regia_editor::asset_panels::AssetPanels>()
            .take_selected()
            .as_deref(),
        Some("assets/generated/brick/brick.png")
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        2,
        "revealing multiple rows stays off the undo stack"
    );
}
