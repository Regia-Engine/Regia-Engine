// SPDX-License-Identifier: MPL-2.0
//! The per-object motion blur limit in scene files (ADR-16999): a reflected save and load round
//! trip through the types the render plugin registers, and a hand-written component that names
//! only what it changes.

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_ecs::reflect::AppTypeRegistry;
use regia_render::{MotionBlurScope, ObjectMotionBlur};
use regia_scene::Transform;
use regia_scene::components::{EntityGuid, Name};
use regia_scene::format::{SCENE_FORMAT_VERSION, SceneFile};
use regia_scene::spawn::{SnapshotFilter, SpawnOptions, snapshot_scene, spawn_scene};

fn scene_world() -> World {
    let mut app = App::new();
    regia_render::register_render_types(&mut app);
    let mut world = std::mem::take(app.world_mut());
    let handle = world
        .get_resource_or_insert_with(AppTypeRegistry::default)
        .0
        .clone();
    let mut registry = handle.write();
    regia_scene::components::register_primitives(&mut registry);
    registry.register::<Transform>();
    registry.register::<Name>();
    registry.register::<EntityGuid>();
    drop(registry);
    world
}

fn the_limit(world: &mut World) -> ObjectMotionBlur {
    let mut query = world.query::<&ObjectMotionBlur>();
    *query.single(world).expect("one limit")
}

#[test]
fn a_limit_survives_save_and_load() {
    let limit = ObjectMotionBlur {
        scale: 0.25,
        scope: MotionBlurScope::OwnMotion,
        keep_spin: 0.75,
    };
    let mut world = scene_world();
    world.spawn((limit, Transform::default(), EntityGuid(Guid::new_random())));
    let saved = snapshot_scene(&mut world, &SnapshotFilter::default())
        .expect("snapshot")
        .to_ron_string()
        .expect("write");
    assert!(
        saved.contains("regia_render::object_motion_blur::ObjectMotionBlur"),
        "{saved}"
    );

    let mut again = scene_world();
    let spawned = spawn_scene(
        &mut again,
        &SceneFile::from_ron_str(&saved).expect("reread"),
        &SpawnOptions::default(),
    )
    .expect("respawn");
    assert!(spawned.warnings.is_empty(), "{:?}", spawned.warnings);
    assert_eq!(the_limit(&mut again), limit);
    let resaved = snapshot_scene(&mut again, &SnapshotFilter::default())
        .expect("snapshot 2")
        .to_ron_string()
        .expect("write 2");
    assert_eq!(resaved, saved, "byte-identical on the second save");
}

#[test]
fn a_hand_written_limit_defaults_what_it_omits() {
    let guid = Guid::new_random();
    let text = format!(
        r#"(
    format_version: {SCENE_FORMAT_VERSION},
    entities: [
        (guid: "{guid}", name: "Hero", components: {{
            "regia_render::object_motion_blur::ObjectMotionBlur": (scale: 0.0),
        }}),
    ],
    resources: {{}},
)"#
    );
    let mut world = scene_world();
    let spawned = spawn_scene(
        &mut world,
        &SceneFile::from_ron_str(&text).expect("scene parses"),
        &SpawnOptions::default(),
    )
    .expect("spawn");
    assert!(spawned.warnings.is_empty(), "{:?}", spawned.warnings);
    assert_eq!(the_limit(&mut world), ObjectMotionBlur::sharp());
}
