// SPDX-License-Identifier: MPL-2.0
//! Navigation bake settings (ADR-8431): hull and radius edits are undoable, and Bake reports
//! polygon and tile counts from the level's static colliders. CPU only.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_editor::command::UndoStack;
use regia_editor::nav_bake_panel::{self, NavHullClass};
use regia_editor::selection::Selection;
use regia_scene::streaming::{LevelStreaming, StreamNavCook};

fn edit_app() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins);
    app.add_plugins(regia_scene::ScenePlugin);
    app.init_resource::<UndoStack>().init_resource::<Selection>();
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    regia_editor::agent_ext::install(app.world_mut());
    app.update();
    app
}

fn cook(app: &App) -> StreamNavCook {
    app.world().resource::<LevelStreaming>().nav.expect("nav cook")
}

fn undo(app: &mut App) {
    app.world_mut()
        .resource_scope(|world, mut stack: Mut<UndoStack>| {
            assert!(stack.undo(world), "undo");
        });
}

#[test]
fn nav_bake_panel_edits_settings_and_bakes() {
    let mut app = edit_app();
    let streaming = LevelStreaming {
        nav: Some(StreamNavCook::default()),
        ..LevelStreaming::default()
    };
    app.world_mut().insert_resource(streaming);
    app.world_mut().spawn((
        regia_scene::prelude::Transform::from_translation(Vec3::new(0.0, -0.1, 0.0)),
        regia_physics::RigidBody::static_body(),
        regia_physics::Collider {
            shape: regia_physics::ColliderShape::Box {
                half_extents: Vec3::new(6.0, 0.1, 6.0),
            },
            ..Default::default()
        },
    ));

    let depth = app.world().resource::<UndoStack>().undo_depth();
    let enabled = app.world().resource::<LevelStreaming>().enabled;
    nav_bake_panel::select_hull(app.world_mut(), NavHullClass::Hover25);
    let hover = cook(&app);
    assert_eq!(hover.agent_radius.to_bits(), 2.5f32.to_bits());
    assert_eq!(hover.agent_height.to_bits(), 4.5f32.to_bits());
    assert_eq!(hover.agent_max_climb.to_bits(), 4.0f32.to_bits());
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth + 1);
    assert_eq!(app.world().resource::<LevelStreaming>().enabled, enabled);

    undo(&mut app);
    assert_eq!(
        cook(&app).agent_radius.to_bits(),
        StreamNavCook::default().agent_radius.to_bits()
    );
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), depth);

    let saved = cook(&app).agent_radius.to_bits();
    nav_bake_panel::edit_agent_radius(app.world_mut(), 0.8).expect("radius");
    assert_eq!(cook(&app).agent_radius.to_bits(), 0.8f32.to_bits());
    let edited = app.world().resource::<UndoStack>().undo_depth();
    assert_eq!(edited, depth + 1);
    assert!(nav_bake_panel::edit_agent_radius(app.world_mut(), f32::NAN).is_err());
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), edited);
    assert_eq!(cook(&app).agent_radius.to_bits(), 0.8f32.to_bits());

    nav_bake_panel::request_bake(app.world_mut(), "level");
    let mut report = None;
    for _ in 0..20_000_000u32 {
        if let Some(done) = nav_bake_panel::poll(app.world_mut()) {
            report = Some(done);
            break;
        }
        std::hint::spin_loop();
    }
    let report = report.expect("bake report");
    assert!(report.ok, "{report:?}");
    assert!(report.polys > 0, "{report:?}");
    assert!(report.tiles > 0, "{report:?}");
    assert!(report.triangles > 0, "{report:?}");
    assert_eq!(app.world().resource::<UndoStack>().undo_depth(), edited);

    undo(&mut app);
    assert_eq!(cook(&app).agent_radius.to_bits(), saved);
    assert!(!app.world().resource::<LevelStreaming>().enabled);
}
