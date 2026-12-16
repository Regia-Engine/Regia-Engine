// SPDX-License-Identifier: MPL-2.0
//! Box handles on every volume-like component (GIZ-07, ADR-14141): post volumes, fog volumes,
//! reflection probes, decals, triggers/colliders, audio reverb zones, and exposure zones.
//!
//! Each volume kind draws its six face grips through one shared box-handle helper. Dragging a face
//! grip resizes one side (opposite face pinned), holding Alt resizes both sides symmetrically, and
//! every drag is one undo step.

use regia::audio::{AudioReverbZone, ReverbZoneShape};
use regia::physics::{Collider, ColliderShape};
use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_editor::collider_handles::ColliderHandleTool;
use regia_editor::command::{UndoStack, redo_world, undo_world};
use regia_editor::selection::{SelectMode, Selection};
use regia_editor::viewport::{EditorCamera, ViewportPanelState, viewport_panel};
use regia_editor::views::{ViewCamera, ViewportLayout};
use regia_render::{
    ExposureZone, ExposureZoneShape, FogVolumeComponent, FogVolumeShape, LocalCapture, PostVolume,
    PostVolumeShape,
};
use regia_scene::GlobalTransform;
use regia_scene::prelude::{FeedOwned, Transform};
use regia_vfx::StaticDecal;
use serde_json::{Value, json};

const SCREEN: egui::Vec2 = egui::vec2(800.0, 600.0);

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>()
        .init_resource::<Selection>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<regia_editor::viewport::ViewportSettings>()
        .init_resource::<EditorCamera>();
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, String> {
    let (_, handler) = world
        .resource::<regia_agent::extension::AgentExtension>()
        .method(method)
        .ok_or_else(|| format!("method `{method}` is not registered"))?;
    handler(world, &params).map_err(|err| {
        err.data
            .as_ref()
            .and_then(|d| d.get("code").or_else(|| d.get("reason")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(err.message)
    })
}

fn vec3_of(v: &Value) -> Vec3 {
    let a = v.as_array().expect("vec3 array");
    Vec3::new(
        a[0].as_f64().expect("x") as f32,
        a[1].as_f64().expect("y") as f32,
        a[2].as_f64().expect("z") as f32,
    )
}

fn spawn_all_volumes(world: &mut World) -> Vec<(&'static str, Entity)> {
    let pose = Transform::from_translation(Vec3::new(0.0, 1.0, 0.0));
    let global = GlobalTransform(pose.compute_affine());
    vec![
        (
            "post_volume",
            world
                .spawn((
                    pose,
                    global,
                    PostVolume {
                        shape: PostVolumeShape::Box {
                            half_extents: [1.0, 1.0, 1.0],
                        },
                        ..PostVolume::default()
                    },
                ))
                .id(),
        ),
        (
            "fog_volume",
            world
                .spawn((
                    pose,
                    global,
                    FogVolumeComponent {
                        shape: FogVolumeShape::Box {
                            half_extents: [1.0, 1.0, 1.0],
                        },
                        density: 0.1,
                    },
                ))
                .id(),
        ),
        (
            "reflection_capture",
            world
                .spawn((pose, global, LocalCapture::new(1, [1.0, 1.0, 1.0])))
                .id(),
        ),
        (
            "decal",
            world
                .spawn((
                    pose,
                    global,
                    StaticDecal {
                        prefab: String::new(),
                        ..StaticDecal::default()
                    },
                ))
                .id(),
        ),
        (
            "trigger_volume",
            world
                .spawn((
                    pose,
                    global,
                    Collider {
                        shape: ColliderShape::Box {
                            half_extents: Vec3::ONE,
                        },
                        sensor: true,
                        ..Collider::default()
                    },
                ))
                .id(),
        ),
        (
            "collider",
            world
                .spawn((
                    pose,
                    global,
                    Collider {
                        shape: ColliderShape::Box {
                            half_extents: Vec3::ONE,
                        },
                        sensor: false,
                        ..Collider::default()
                    },
                ))
                .id(),
        ),
        (
            "audio_zone",
            world
                .spawn((
                    pose,
                    global,
                    AudioReverbZone {
                        shape: ReverbZoneShape::Box {
                            half_extents: Vec3::ONE,
                        },
                        ..AudioReverbZone::default()
                    },
                ))
                .id(),
        ),
        (
            "exposure_zone",
            world
                .spawn((
                    pose,
                    global,
                    ExposureZone {
                        shape: ExposureZoneShape::Box {
                            half_extents: [1.0, 1.0, 1.0],
                        },
                        ..ExposureZone::default()
                    },
                ))
                .id(),
        ),
    ]
}

/// GIZ-07: every volume-like component exposes six box face grips through the shared helper;
/// dragging a face resizes one side by default (pinning the opposite face), `symmetric: true`
/// resizes both sides symmetrically about the center, and every drag is one undo step.
#[test]
fn every_volume_kind_exposes_box_grips_and_drags_one_side_or_symmetrically_as_one_undo_step() {
    let mut app = edit_app();
    let world = app.world_mut();
    let volumes = spawn_all_volumes(world);

    let toggle = call(world, "editor.volume_handles", json!({ "enabled": true }))
        .expect("editor.volume_handles toggles the tool");
    assert_eq!(toggle["enabled"], json!(true));

    for (expected_kind, entity) in volumes {
        let listed = call(
            world,
            "editor.volume_handles",
            json!({ "entity": entity.to_bits() }),
        )
        .unwrap_or_else(|e| panic!("{expected_kind}: list failed: {e}"));
        assert_eq!(listed["kind"], json!(expected_kind), "{expected_kind}");
        let handles = listed["handles"].as_array().expect("handles array");
        assert_eq!(handles.len(), 6, "{expected_kind}: six face grips");
        let start_center = vec3_of(&listed["center"]);
        let start_half = vec3_of(&listed["half_extents"]);

        // One-sided drag: pull +X face out by +2.0 m.
        // Opposite (-X) face stays at start_center.x - start_half.x; +X face moves to
        // start_center.x + start_half.x + 2.0, so half_extent.x grows by +1.0 and center.x shifts +1.0.
        let one_side_target = start_center + Vec3::X * (start_half.x + 2.0);
        let depth_before = world.resource::<UndoStack>().undo_depth();
        let dragged = call(
            world,
            "editor.volume_handle_drag",
            json!({
                "entity": entity.to_bits(),
                "handle": "extent_x+",
                "to": one_side_target.to_array(),
                "steps": 8,
            }),
        )
        .unwrap_or_else(|e| panic!("{expected_kind}: one-sided drag failed: {e}"));
        assert_eq!(dragged["changed"], json!(true), "{expected_kind}");
        assert_eq!(dragged["symmetric"], json!(false), "{expected_kind}");
        let after_center = vec3_of(&dragged["center"]);
        let after_half = vec3_of(&dragged["half_extents"]);
        assert!(
            ((after_center.x - after_half.x) - (start_center.x - start_half.x)).abs() < 1e-3,
            "{expected_kind}: -X face stayed pinned (before {}, after {})",
            start_center.x - start_half.x,
            after_center.x - after_half.x
        );
        assert!(
            ((after_center.x + after_half.x) - one_side_target.x).abs() < 1e-3,
            "{expected_kind}: +X face reached target"
        );
        assert!(
            (after_half.x - (start_half.x + 1.0)).abs() < 1e-3,
            "{expected_kind}: half_extent.x grew by half the delta"
        );
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth_before + 1,
            "{expected_kind}: 8 steps is one undo entry"
        );

        // Undo restores both extent and center atomically; redo re-applies.
        assert!(undo_world(world), "{expected_kind}: undo");
        let undone = call(
            world,
            "editor.volume_handles",
            json!({ "entity": entity.to_bits() }),
        )
        .expect("list after undo");
        assert!(
            (vec3_of(&undone["center"]) - start_center).length() < 1e-4,
            "{expected_kind}: undo restored center"
        );
        assert!(
            (vec3_of(&undone["half_extents"]) - start_half).length() < 1e-4,
            "{expected_kind}: undo restored half_extents"
        );
        assert!(redo_world(world), "{expected_kind}: redo");
        assert!(undo_world(world), "{expected_kind}: undo back to start");

        // Symmetric drag (Alt modifier): pull +X face out by +2.0 m.
        // Center stays fixed; half_extent.x grows by +2.0 (both faces move equally).
        let sym_target = start_center + Vec3::X * (start_half.x + 2.0);
        let depth_before = world.resource::<UndoStack>().undo_depth();
        let sym = call(
            world,
            "editor.volume_handle_drag",
            json!({
                "entity": entity.to_bits(),
                "handle": "extent_x+",
                "to": sym_target.to_array(),
                "symmetric": true,
                "steps": 6,
            }),
        )
        .unwrap_or_else(|e| panic!("{expected_kind}: symmetric drag failed: {e}"));
        assert_eq!(sym["changed"], json!(true), "{expected_kind}");
        assert_eq!(sym["symmetric"], json!(true), "{expected_kind}");
        let sym_center = vec3_of(&sym["center"]);
        let sym_half = vec3_of(&sym["half_extents"]);
        assert!(
            (sym_center - start_center).length() < 1e-4,
            "{expected_kind}: symmetric drag keeps center fixed"
        );
        assert!(
            (sym_half.x - (start_half.x + 2.0)).abs() < 1e-3,
            "{expected_kind}: symmetric drag grows half_extent by full delta"
        );
        assert_eq!(
            world.resource::<UndoStack>().undo_depth(),
            depth_before + 1,
            "{expected_kind}: symmetric drag is one undo entry"
        );
        assert!(undo_world(world), "{expected_kind}: undo symmetric");
    }

    // Refusals: missing volume, unknown handle, unknown kind, feed-owned entity.
    let bare = world.spawn(Transform::IDENTITY).id();
    assert_eq!(
        call(
            world,
            "editor.volume_handles",
            json!({ "entity": bare.to_bits() })
        )
        .expect_err("bare"),
        "volume_missing"
    );
    let post = world.spawn((Transform::IDENTITY, PostVolume::default())).id();
    assert_eq!(
        call(
            world,
            "editor.volume_handles",
            json!({ "entity": post.to_bits(), "kind": "unknown_vol" })
        )
        .expect_err("unknown kind"),
        "volume_kind_unknown"
    );
    assert_eq!(
        call(
            world,
            "editor.volume_handle_drag",
            json!({ "entity": post.to_bits(), "handle": "bogus", "to": [1.0, 0.0, 0.0] })
        )
        .expect_err("unknown handle"),
        "volume_handle_unknown"
    );
    world.entity_mut(post).insert(FeedOwned {
        key: "dcc".to_owned(),
    });
    assert_eq!(
        call(
            world,
            "editor.volume_handle_drag",
            json!({ "entity": post.to_bits(), "handle": "extent_x+", "to": [2.0, 0.0, 0.0] })
        )
        .expect_err("feed owned"),
        "volume_feed_owned"
    );
}

struct ViewportRig {
    ctx: egui::Context,
    world: World,
    state: ViewportPanelState,
    full: egui::Rect,
}

impl ViewportRig {
    fn new(mut world: World) -> Self {
        world.get_resource_or_insert_with(Selection::default);
        world.get_resource_or_insert_with(UndoStack::new);
        let mut state = ViewportPanelState::default();
        state.toolbar = false;
        let mut rig = Self {
            ctx: egui::Context::default(),
            world,
            state,
            full: egui::Rect::NOTHING,
        };
        rig.frame(Vec::new());
        rig
    }

    fn frame(&mut self, events: Vec<egui::Event>) {
        self.frame_with_modifiers(events, egui::Modifiers::NONE);
    }

    fn frame_with_modifiers(&mut self, mut events: Vec<egui::Event>, modifiers: egui::Modifiers) {
        let Self {
            ctx,
            world,
            state,
            full,
        } = self;
        events.insert(0, egui::Event::ModifiersChanged(modifiers));
        let raw = egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(ui, |ui| {
                    *full = ui.available_rect_before_wrap();
                    viewport_panel(ui, world, None, state);
                });
        });
        out.textures_delta.clear();
    }

    fn screen(&self, point: Vec3) -> egui::Pos2 {
        let rect = self.full;
        let layout = self.world.resource::<ViewportLayout>().clone();
        let (kind, camera) = layout.pane_camera(&self.world, 0);
        let at = ViewCamera::of(kind, &camera)
            .project(point, Vec2::new(rect.width(), rect.height()))
            .expect("point in view");
        rect.left_top() + egui::vec2(at.x, at.y)
    }

    fn drag_with_modifiers(&mut self, from: egui::Pos2, to: egui::Pos2, modifiers: egui::Modifiers) {
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        };
        self.frame_with_modifiers(vec![egui::Event::PointerMoved(from)], modifiers);
        self.frame_with_modifiers(Vec::new(), modifiers);
        self.frame_with_modifiers(vec![press(from, true)], modifiers);
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            self.frame_with_modifiers(vec![egui::Event::PointerMoved(from.lerp(to, t))], modifiers);
        }
        self.frame_with_modifiers(vec![press(to, false)], modifiers);
    }
}

/// GIZ-07 viewport pointer drag: dragging a PostVolume face grip without modifiers resizes one
/// side (shifting the entity center so the opposite face stays fixed), and dragging with Alt
/// resizes both sides symmetrically (center unchanged), each as one undo step.
#[test]
fn viewport_face_drag_resizes_one_side_and_alt_resizes_symmetrically() {
    let mut world = World::new();
    let start_pos = Vec3::new(0.0, 1.0, 0.0);
    let pose = Transform::from_translation(start_pos);
    let entity = world
        .spawn((
            pose,
            GlobalTransform(pose.compute_affine()),
            PostVolume {
                shape: PostVolumeShape::Box {
                    half_extents: [1.0, 1.0, 1.0],
                },
                ..PostVolume::default()
            },
        ))
        .id();
    let mut sel = Selection::default();
    sel.select(entity, SelectMode::Replace);
    world.insert_resource(sel);
    let mut tool = ColliderHandleTool::default();
    tool.enabled = true;
    world.insert_resource(tool);

    let mut rig = ViewportRig::new(world);
    let face_pos = start_pos + Vec3::X;
    let from = rig.screen(face_pos);
    let to = rig.screen(start_pos + Vec3::X * 2.0);

    // 1. Default drag (no Alt): one-sided resize.
    rig.drag_with_modifiers(from, to, egui::Modifiers::NONE);
    let after_t = rig.world.get::<Transform>(entity).expect("transform").translation;
    let PostVolumeShape::Box { half_extents } = rig.world.get::<PostVolume>(entity).expect("post").shape
    else {
        panic!("box");
    };
    assert!(
        (after_t.x - start_pos.x).abs() > 0.1,
        "one-sided viewport drag shifts center (got {after_t:?})"
    );
    assert!(
        ((after_t.x - half_extents[0]) - (start_pos.x - 1.0)).abs() < 0.05,
        "opposite -X face stays pinned (min_x = {})",
        after_t.x - half_extents[0]
    );
    assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);
    assert!(undo_world(&mut rig.world));
    assert_eq!(
        rig.world.get::<Transform>(entity).expect("transform").translation,
        start_pos
    );

    // 2. Alt-held drag: symmetric resize (center stays at start_pos).
    rig.drag_with_modifiers(from, to, egui::Modifiers::ALT);
    let sym_t = rig.world.get::<Transform>(entity).expect("transform").translation;
    let PostVolumeShape::Box {
        half_extents: sym_half,
    } = rig.world.get::<PostVolume>(entity).expect("post").shape
    else {
        panic!("box");
    };
    assert!(
        (sym_t - start_pos).length() < 1e-4,
        "Alt drag keeps center fixed (got {sym_t:?})"
    );
    assert!(
        sym_half[0] > 1.2,
        "Alt drag grew half_extent symmetrically (got {sym_half:?})"
    );
    assert_eq!(rig.world.resource::<UndoStack>().undo_depth(), 1);
}
