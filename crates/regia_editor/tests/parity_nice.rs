// SPDX-License-Identifier: MPL-2.0
//! NICE parity acceptance through the real agent dispatcher.
use regia_agent::protocol::{Request, RpcError};
use regia_agent::server::Inbound;
use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use serde_json::{Value, json};

struct Rig {
    app: App,
    inbox: crossbeam_channel::Sender<Inbound>,
    root: std::path::PathBuf,
    next: u64,
}
impl Rig {
    fn new() -> Self {
        let root = regia_test_utils::unique_temp_dir("parity-nice");
        std::fs::create_dir_all(&root).expect("project");
        let mut app = App::new();
        app.add_plugins(MinimalPlugins);
        app.add_plugins(regia_scene::ScenePlugin);
        app.register_type::<regia_render::PointLight>();
        app.init_resource::<UndoStack>();
        app.init_resource::<regia_editor::selection::Selection>();
        app.insert_resource(regia_editor::editor_prefs::EditorConfigPaths::at(
            root.join("config"),
        ));
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.clone()),
        });
        app.insert_resource(regia_editor::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        app.add_plugins(regia_agent::AgentPlugin);
        regia_editor::agent_ext::install(app.world_mut());
        app.finish_plugins();
        app.update();
        let (inbox, requests) = crossbeam_channel::unbounded();
        app.world_mut().insert_resource(regia_agent::AgentInbox(requests));
        Self {
            app,
            inbox,
            root,
            next: 0,
        }
    }
    fn send(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: method.into(),
                    params,
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        let response = answer.try_recv().expect("response");
        match response.error {
            Some(e) => Err(e),
            None => Ok(response.result.expect("result")),
        }
    }
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(method, params)
            .unwrap_or_else(|e| panic!("{method}: {e:?}"))
    }
}
impl Drop for Rig {
    fn drop(&mut self) {
        let app = std::mem::take(&mut self.app);
        drop(app);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
#[test]
fn radial_keyboard_cancel_and_disabled_actions() {
    let mut rig = Rig::new();
    let state = rig.call("editor.radial_menu", json!({"op":"open"}));
    assert_eq!(state["open"], true);
    assert_eq!(
        state["entries"][0]["enabled"], false,
        "undo disabled on empty stack"
    );
    rig.call("editor.radial_menu", json!({"op":"step", "delta":1}));
    let state = rig.call("editor.radial_menu", json!({"op":"cancel"}));
    assert_eq!(state["open"], false);
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
}
#[test]
fn fill_down_is_atomic_and_one_undo_step() {
    let mut rig = Rig::new();
    let e = rig
        .app
        .world_mut()
        .spawn(regia_render::PointLight {
            intensity: 7.0,
            radius: 2.0,
            ..Default::default()
        })
        .id();
    rig.call(
        "editor.field_fill_down",
        json!({"entity":e.to_bits(),"component":"PointLight","source":"intensity","targets":["radius"]}),
    );
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(e)
            .expect("light")
            .radius,
        7.0
    );
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);
    rig.call("editor.undo", json!({}));
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(e)
            .expect("light")
            .radius,
        2.0
    );
    assert!(rig.send("editor.field_fill_down", json!({"entity":e.to_bits(),"component":"PointLight","source":"intensity","targets":["radius","cast_shadows"]})).is_err());
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(e)
            .expect("light")
            .radius,
        2.0,
        "no partial edit"
    );
}
#[test]
fn mesh_drop_rejects_non_mesh_without_changing_effect() {
    let mut rig = Rig::new();
    let def = regia_editor::vfx_editor::template("sparks");
    std::fs::write(rig.root.join("sparks.vfx.ron"), def.to_ron().expect("ron")).expect("write");
    rig.call("editor.vfx_open", json!({"path":"sparks.vfx.ron"}));
    let error = rig
        .send(
            "editor.vfx_edit",
            json!({"op":"assign_mesh","emitter":0,"path":"notes.txt"}),
        )
        .expect_err("reject non mesh");
    assert_eq!(error.data.expect("data")["reason"], "vfx_editor_bad_value");
    assert_eq!(rig.call("editor.vfx_state", json!({}))["dirty"], false);
}

fn write_mesh(rig: &Rig) {
    let mesh = regia_procgen::exec::GeneratedMesh {
        positions: vec![[-0.5, 0.0, 0.0], [0.5, 0.0, 0.0], [0.0, 1.0, 0.0]],
        normals: vec![[0.0, 0.0, 1.0]; 3],
        uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.5, 1.0]],
        indices: vec![0, 1, 2],
        ..Default::default()
    };
    let bytes = regia_asset_pipeline::generated_mesh_export::generated_mesh_glb("shard", &mesh).expect("glb");
    std::fs::write(rig.root.join("shard.glb"), bytes).expect("mesh");
}
fn open_effect(rig: &mut Rig) {
    let mut def = regia_editor::vfx_editor::template("sparks");
    def.emitters[0].init.size = regia_vfx::format::RangeDef { min: 0.5, max: 0.5 };
    std::fs::write(rig.root.join("sparks.vfx.ron"), def.to_ron().expect("ron")).expect("write");
    rig.call("editor.vfx_open", json!({"path":"sparks.vfx.ron"}));
}
#[test]
fn mesh_drop_saves_reopens_and_undoes_without_format_change() {
    let mut rig = Rig::new();
    write_mesh(&rig);
    open_effect(&mut rig);
    let version = regia_vfx::format::VFX_FORMAT_VERSION;
    let state = rig.call(
        "editor.vfx_edit",
        json!({"op":"assign_mesh","emitter":0,"path":"shard.glb"}),
    );
    assert_eq!(state["emitters"][0]["mesh"], "shard.glb");
    assert_eq!(state["emitters"][0]["draw_list"], "mesh");
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);
    rig.call("editor.vfx_edit", json!({"op":"undo"}));
    assert_eq!(
        rig.call("editor.vfx_state", json!({}))["emitters"][0]["mesh"],
        Value::Null
    );
    rig.call("editor.vfx_edit", json!({"op":"redo"}));
    rig.call("editor.vfx_edit", json!({"op":"save"}));
    let saved = std::fs::read_to_string(rig.root.join("sparks.vfx.ron")).expect("saved");
    let def = regia_vfx::format::VfxSystemDef::from_ron(&saved).expect("loader");
    assert_eq!(def.version, version);
    assert_eq!(def.emitters[0].render.mesh.as_deref(), Some("shard.glb"));
    let state = rig.call("editor.vfx_open", json!({"path":"sparks.vfx.ron"}));
    assert_eq!(state["emitters"][0]["mesh"], "shard.glb");
    for path in ["../outside.glb", "/outside.glb", "missing.glb"] {
        assert!(
            rig.send(
                "editor.vfx_edit",
                json!({"op":"assign_mesh","emitter":0,"path":path})
            )
            .is_err()
        );
        assert_eq!(rig.call("editor.vfx_state", json!({}))["dirty"], false);
    }
}

#[derive(Component, Reflect, Clone, Default)]
#[reflect(Component, Default)]
struct ProtectedFields {
    source: f32,
    first: f32,
    #[reflect(@regia_ecs::attrs::ReadOnly)]
    locked: f32,
    #[reflect(@regia_ecs::attrs::Hidden)]
    hidden: f32,
    #[reflect(@regia_ecs::attrs::Range(0.0..=1.0))]
    limited: f32,
    enabled: bool,
    #[reflect(@regia_ecs::attrs::EditCondition("enabled"))]
    conditional: f32,
}
#[test]
fn protected_fill_targets_refuse_every_write() {
    let mut rig = Rig::new();
    rig.app.register_type::<ProtectedFields>();
    let entity = rig
        .app
        .world_mut()
        .spawn(ProtectedFields {
            source: 7.0,
            first: 2.0,
            ..Default::default()
        })
        .id();
    for target in ["locked", "hidden", "limited", "conditional", "absent", "source"] {
        let error = rig.send("editor.field_fill_down",json!({"entity":entity.to_bits(),"component":"ProtectedFields","source":"source","targets":["first",target]})).expect_err("refused");
        assert_eq!(error.data.expect("data")["reason"], "fill_down_invalid");
        assert_eq!(
            rig.app
                .world()
                .get::<ProtectedFields>(entity)
                .expect("component")
                .first,
            2.0
        );
        assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
    }
    for source in ["locked", "hidden", "conditional"] {
        let error = rig.send("editor.field_fill_down",json!({"entity":entity.to_bits(),"component":"ProtectedFields","source":source,"targets":["first"]})).expect_err("protected source");
        assert_eq!(error.data.expect("data")["reason"], "fill_down_invalid");
        assert_eq!(
            rig.app
                .world()
                .get::<ProtectedFields>(entity)
                .expect("component")
                .first,
            2.0
        );
        assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
    }
}
fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}
fn wheel_frame(ctx: &egui::Context, rig: &mut Rig, events: Vec<egui::Event>) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(800.0, 600.0),
        )),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        regia_editor::radial_menu::frame(ui.ctx(), rig.app.world_mut())
    });
    output.textures_delta.clear();
}
#[test]
fn radial_keyboard_invokes_the_existing_undo_operation() {
    let mut rig = Rig::new();
    let entity = rig
        .app
        .world_mut()
        .spawn(regia_render::PointLight {
            intensity: 7.0,
            radius: 2.0,
            ..Default::default()
        })
        .id();
    rig.call(
        "editor.field_fill_down",
        json!({"entity":entity.to_bits(),"component":"PointLight","source":"intensity","targets":["radius"]}),
    );
    let ctx = egui::Context::default();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        ui.button("Focused Inspector button").request_focus();
    });
    output.textures_delta.clear();
    assert!(ctx.egui_wants_keyboard_input(), "a button holds keyboard focus");
    wheel_frame(&ctx, &mut rig, vec![key(egui::Key::F10, egui::Modifiers::SHIFT)]);
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], true);
    wheel_frame(
        &ctx,
        &mut rig,
        vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["selected"], 0);
    wheel_frame(&ctx, &mut rig, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(entity)
            .expect("component")
            .radius,
        2.0
    );
}

#[derive(Component, Reflect, Default)]
#[reflect(Component, Default)]
struct NiceEvidence {
    radial: bool,
    filled: bool,
    mesh: bool,
}

impl Rig {
    fn expect(&mut self, entity: Entity, path: &str, value: Value) {
        let condition =
            json!({"entity":entity.to_bits(),"component":"NiceEvidence","path":path,"op":"eq","value":value});
        assert_eq!(
            self.call("play.wait_until", json!({"condition":condition}))["satisfied"],
            true
        );
        assert_eq!(
            self.call(
                "play.expect",
                json!({"assertions":[{"name":path,"condition":condition}]})
            )["pass"],
            true
        );
    }
    fn screenshot(&mut self, name: &str, image: &egui::ColorImage) {
        self.app.init_resource::<regia_render::ScreenshotRequests>();
        let window = self.app.world_mut().spawn_empty().id();
        self.next += 1;
        let (reply, answer) = crossbeam_channel::bounded(1);
        self.inbox
            .send(Inbound {
                request: Request {
                    jsonrpc: "2.0".into(),
                    id: Some(json!(self.next)),
                    method: "seeing.screenshot".into(),
                    params: json!({"entity":window.to_bits()}),
                },
                reply,
            })
            .expect("inbox");
        self.app.update();
        let callbacks = self
            .app
            .world_mut()
            .resource_mut::<regia_render::ScreenshotRequests>()
            .take_for(window);
        assert_eq!(callbacks.len(), 1, "agent queued a real headless UI capture");
        let rgba: Vec<u8> = image.pixels.iter().flat_map(|p| p.to_array()).collect();
        for callback in callbacks {
            callback(Ok(regia_render::CapturedImage {
                width: image.width() as u32,
                height: image.height() as u32,
                rgba: rgba.clone(),
            }));
        }
        let response = answer.try_recv().expect("screenshot reply");
        assert!(response.error.is_none(), "{:?}", response.error);
        assert_eq!(response.result.expect("image")["width"], image.width());
        let dir = std::env::var_os("REGIA_EVIDENCE_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| self.root.join("evidence"));
        std::fs::create_dir_all(&dir).expect("evidence dir");
        std::fs::write(
            dir.join(format!("{name}.png")),
            regia_editor::ui_capture::png_bytes(image).expect("png"),
        )
        .expect("evidence");
        let first = image.pixels[0];
        assert!(
            image.pixels.iter().filter(|p| **p != first).count() > 1000,
            "UI capture contains visible controls"
        );
    }
}
#[test]
fn headless_agent_screenshots_and_expect_for_all_three_rows() {
    let device = regia_render::RenderDevice::headless().expect("lavapipe adapter");
    let mut rig = Rig::new();
    rig.app.world_mut().insert_resource(device.clone());
    rig.app.register_type::<NiceEvidence>();
    let lamp = rig
        .app
        .world_mut()
        .spawn(regia_render::PointLight {
            intensity: 7.0,
            radius: 2.0,
            ..Default::default()
        })
        .id();
    rig.call(
        "editor.field_fill_down",
        json!({"entity":lamp.to_bits(),"component":"PointLight","source":"intensity","targets":["radius"]}),
    );
    let filled = rig
        .app
        .world()
        .get::<regia_render::PointLight>(lamp)
        .expect("light")
        .radius
        == 7.0;
    rig.call("editor.radial_menu", json!({"op":"open"}));
    let radial = rig.call("editor.radial_menu", json!({}))["open"] == true;
    let radial_image = regia_editor::ui_capture::render_ui_offscreen(&device, [800, 600], 1.0, 3, |ui| {
        regia_editor::theme::apply(ui.ctx(), &regia_editor::theme::ThemeTokens::high_contrast());
        ui.ctx().all_styles_mut(|style| style.animation_time = 0.0);
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
        regia_editor::radial_menu::frame(ui.ctx(), rig.app.world_mut())
    })
    .expect("radial");
    rig.screenshot("p031-radial", &radial_image);
    rig.call("editor.radial_menu", json!({"op":"cancel"}));
    let inspector_image = regia_editor::ui_capture::render_ui_offscreen(&device, [800, 800], 1.0, 3, |ui| {
        regia_editor::theme::apply(ui.ctx(), &regia_editor::theme::ThemeTokens::paper());
        ui.ctx().all_styles_mut(|style| style.animation_time = 0.0);
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
        ui.push_id(("field-fill-down", lamp.to_bits(), "PointLight"), |ui| {
            ui.vertical(|ui| {
                let id = ui.make_persistent_id(egui::IdSalt::new("fill-down-controls"));
                let mut state =
                    egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, true);
                state.set_open(true);
                state.store(ui.ctx());
            });
        });
        regia_editor::inspector::component_ui(ui, rig.app.world_mut(), lamp, "PointLight", &[]);
    })
    .expect("inspector");
    let background = inspector_image.pixels[700 * inspector_image.width() + 400];
    assert!(
        inspector_image
            .pixels
            .chunks_exact(inspector_image.width())
            .skip(210)
            .take(220)
            .flatten()
            .filter(|pixel| **pixel != background)
            .count()
            > 500,
        "the expanded fill range controls appear below the field rows"
    );
    rig.screenshot("p127-fill-down", &inspector_image);
    write_mesh(&rig);
    open_effect(&mut rig);
    let assigned = rig.call(
        "editor.vfx_edit",
        json!({"op":"assign_mesh","emitter":0,"path":"shard.glb"}),
    );
    let mesh = assigned["emitters"][0]["mesh"] == "shard.glb";
    let preview = rig.call(
        "editor.vfx_preview",
        json!({"time":0.1,"width":160,"height":120,"png":true}),
    );
    assert!(
        preview["counters"]["mesh"].as_u64().expect("mesh particles") > 0,
        "registered mesh draws: {preview}"
    );
    assert!(
        preview["coverage"].as_f64().expect("coverage") > 0.0,
        "assigned geometry changes preview pixels"
    );
    let assigned_png_path = std::path::PathBuf::from(preview["png"].as_str().expect("assigned PNG"));
    let assigned_png = std::fs::read(&assigned_png_path).expect("assigned pixels");
    rig.call("editor.vfx_edit", json!({"op":"clear_mesh","emitter":0}));
    let cube_preview = rig.call(
        "editor.vfx_preview",
        json!({"time":0.1,"width":160,"height":120,"png":true}),
    );
    let cube_png_path = std::path::PathBuf::from(cube_preview["png"].as_str().expect("cube PNG"));
    let cube_png = std::fs::read(&cube_png_path).expect("cube pixels");
    assert_ne!(
        assigned_png, cube_png,
        "the assigned triangle renders differently from the built-in cube"
    );
    if let Some(dir) = std::env::var_os("REGIA_EVIDENCE_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).expect("evidence");
        std::fs::write(dir.join("p176-assigned-mesh-preview.png"), &assigned_png).expect("assigned evidence");
        std::fs::write(dir.join("p176-builtin-control.png"), &cube_png).expect("control evidence");
    }
    std::fs::remove_file(assigned_png_path).expect("cleanup assigned PNG");
    std::fs::remove_file(cube_png_path).expect("cleanup control PNG");
    rig.call("editor.vfx_edit", json!({"op":"undo"}));
    rig.call("editor.vfx_edit", json!({"op":"scrub","time":0.1}));
    let vfx_image = regia_editor::ui_capture::render_ui_offscreen(&device, [900, 900], 1.0, 3, |ui| {
        regia_editor::theme::apply(ui.ctx(), &regia_editor::theme::ThemeTokens::high_contrast());
        ui.ctx().all_styles_mut(|style| style.animation_time = 0.0);
        ui.painter()
            .rect_filled(ui.max_rect(), 0.0, ui.visuals().panel_fill);
        regia_editor::vfx_editor::panel::vfx_editor_panel(ui, rig.app.world_mut(), Some(&device))
    })
    .expect("effect panel");
    rig.screenshot("p176-effect-mesh", &vfx_image);
    let entity = rig
        .app
        .world_mut()
        .spawn(NiceEvidence { radial, filled, mesh })
        .id();
    for path in ["radial", "filled", "mesh"] {
        rig.expect(entity, path, json!(true));
    }
}

#[test]
fn a_fill_range_commits_and_restores_all_targets_together() {
    let mut rig = Rig::new();
    rig.app.register_type::<ProtectedFields>();
    let entity = rig
        .app
        .world_mut()
        .spawn(ProtectedFields {
            source: 0.7,
            first: 0.2,
            limited: 0.3,
            conditional: 0.4,
            enabled: true,
            ..Default::default()
        })
        .id();
    rig.call("editor.field_fill_down",json!({"entity":entity.to_bits(),"component":"ProtectedFields","source":"source","targets":["first","limited","conditional"]}));
    let values = |rig: &Rig| {
        let v = rig.app.world().get::<ProtectedFields>(entity).expect("component");
        (v.first, v.limited, v.conditional)
    };
    assert_eq!(values(&rig), (0.7, 0.7, 0.7));
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);
    rig.call("editor.undo", json!({}));
    assert_eq!(values(&rig), (0.2, 0.3, 0.4));
    rig.call("editor.redo", json!({}));
    assert_eq!(values(&rig), (0.7, 0.7, 0.7));
}

#[test]
fn unavailable_mesh_references_remain_openable_and_repairable() {
    let mut rig = Rig::new();
    let mut def = regia_editor::vfx_editor::template("sparks");
    def.emitters[0].render.mode = regia_vfx::format::RenderMode::Mesh;
    def.emitters[0].render.mesh = Some("runtime-registered-shard".into());
    let text = def.to_ron().expect("ron");
    std::fs::write(rig.root.join("sparks.vfx.ron"), &text).expect("write");
    let state = rig.call("editor.vfx_open", json!({"path":"sparks.vfx.ron"}));
    assert_eq!(state["emitters"][0]["mesh"], "runtime-registered-shard");
    assert_eq!(state["dirty"], false);
    rig.call("editor.vfx_edit", json!({"op":"clear_mesh","emitter":0}));
    let state = rig.call("editor.vfx_state", json!({}));
    assert_eq!(state["emitters"][0]["mesh"], Value::Null);
    assert_eq!(state["emitters"][0]["draw_list"], "mesh");
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);
    rig.call("editor.vfx_edit", json!({"op":"undo"}));
    rig.call("editor.vfx_edit", json!({"op":"save"}));
    assert_eq!(
        std::fs::read_to_string(rig.root.join("sparks.vfx.ron")).expect("saved"),
        text
    );
}

#[test]
fn radial_dead_zone_disabled_confirmation_and_bad_input_do_not_edit() {
    let mut rig = Rig::new();
    rig.call("editor.radial_menu", json!({"op":"open"}));
    assert!(rig.call("editor.radial_menu", json!({"op":"point","x":0.1,"y":0.0}))["selected"].is_null());
    rig.call("editor.radial_menu", json!({"op":"point","x":0.0,"y":1.0}));
    let state = rig.call("editor.radial_menu", json!({"op":"confirm"}));
    assert_eq!(state["open"], true, "disabled Undo does not execute");
    for params in [
        json!({"op":3}),
        json!({"op":"step","delta":13}),
        json!({"op":"point","x":2,"y":0}),
        json!({"op":"unknown"}),
    ] {
        let error = rig.send("editor.radial_menu", params).expect_err("invalid input");
        assert_eq!(error.data.expect("data")["reason"], "radial_menu_invalid");
    }
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
    assert_eq!(
        rig.call("agent.guide", json!({"topic":"editor-nice-parity"}))["topic"],
        "editor-nice-parity"
    );
}

#[cfg(unix)]
#[test]
fn a_mesh_symlink_outside_the_project_is_refused_before_loading() {
    let mut rig = Rig::new();
    write_mesh(&rig);
    open_effect(&mut rig);
    let outside = regia_test_utils::unique_temp_dir("nice-external-mesh");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::copy(rig.root.join("shard.glb"), outside.join("outside.glb")).expect("fixture");
    std::os::unix::fs::symlink(outside.join("outside.glb"), rig.root.join("link.glb")).expect("symlink");
    let error = rig
        .send(
            "editor.vfx_edit",
            json!({"op":"assign_mesh","emitter":0,"path":"link.glb"}),
        )
        .expect_err("confined");
    assert_eq!(error.data.expect("data")["reason"], "vfx_editor_bad_path");
    assert_eq!(rig.call("editor.vfx_state", json!({}))["dirty"], false);
    std::fs::remove_dir_all(outside).expect("cleanup");
}

#[derive(Component, Reflect, Clone, Default)]
#[reflect(Component, Default)]
struct WideNumbers {
    source: u128,
    target: u128,
}
#[test]
fn numeric_fill_preserves_wide_integer_bits() {
    let mut rig = Rig::new();
    rig.app.register_type::<WideNumbers>();
    let value = (1_u128 << 127) | 127;
    let e = rig
        .app
        .world_mut()
        .spawn(WideNumbers {
            source: value,
            target: 0,
        })
        .id();
    rig.call(
        "editor.field_fill_down",
        json!({"entity":e.to_bits(),"component":"WideNumbers","source":"source","targets":["target"]}),
    );
    assert_eq!(
        rig.app.world().get::<WideNumbers>(e).expect("numbers").target,
        value
    );
    assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 1);
    rig.call("editor.undo", json!({}));
    assert_eq!(rig.app.world().get::<WideNumbers>(e).expect("numbers").target, 0);
}

#[test]
fn a_primary_click_in_a_radial_sector_invokes_its_command() {
    let mut rig = Rig::new();
    let e = rig
        .app
        .world_mut()
        .spawn(regia_render::PointLight {
            intensity: 7.0,
            radius: 2.0,
            ..Default::default()
        })
        .id();
    rig.call(
        "editor.field_fill_down",
        json!({"entity":e.to_bits(),"component":"PointLight","source":"intensity","targets":["radius"]}),
    );
    rig.call("editor.radial_menu", json!({"op":"open"}));
    let ctx = egui::Context::default();
    wheel_frame(&ctx, &mut rig, Vec::new());
    let at = egui::pos2(400.0, 240.0);
    wheel_frame(&ctx, &mut rig, vec![egui::Event::PointerMoved(at)]);
    let button = |pressed| egui::Event::PointerButton {
        pos: at,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    wheel_frame(&ctx, &mut rig, vec![button(true)]);
    wheel_frame(&ctx, &mut rig, vec![button(false)]);
    assert_eq!(
        rig.app
            .world()
            .get::<regia_render::PointLight>(e)
            .expect("light")
            .radius,
        2.0
    );
    assert_eq!(rig.call("editor.radial_menu", json!({}))["open"], false);
}

#[test]
fn malformed_fill_requests_and_nonfinite_sources_leave_history_empty() {
    let mut rig = Rig::new();
    let e = rig
        .app
        .world_mut()
        .spawn(regia_render::PointLight {
            intensity: f32::NAN,
            radius: 2.0,
            ..Default::default()
        })
        .id();
    let request =
        json!({"entity":e.to_bits(), "component":"PointLight", "source":"intensity", "targets":["radius"]});
    let mut cases = vec![request.clone()];
    for targets in [
        json!([]),
        json!(["radius", "radius"]),
        json!([7]),
        json!(vec!["radius"; 129]),
        json!(["color"]),
    ] {
        let mut params = request.clone();
        params["targets"] = targets;
        cases.push(params);
    }
    for key in ["entity", "component", "source", "targets"] {
        let mut params = request.clone();
        params.as_object_mut().expect("object").remove(key);
        cases.push(params);
    }
    for (index, params) in cases.into_iter().enumerate() {
        let source = if index == 0 { f32::NAN } else { 7.0 };
        rig.app
            .world_mut()
            .get_mut::<regia_render::PointLight>(e)
            .expect("light")
            .intensity = source;
        let error = rig
            .send("editor.field_fill_down", params)
            .expect_err("invalid request");
        assert_eq!(error.data.expect("data")["reason"], "fill_down_invalid");
        let light = rig.app.world().get::<regia_render::PointLight>(e).expect("light");
        assert_eq!(light.intensity.to_bits(), source.to_bits());
        assert_eq!(light.radius, 2.0);
        assert_eq!(rig.app.world().resource::<UndoStack>().undo_depth(), 0);
    }
}
