// SPDX-License-Identifier: MPL-2.0
//! What outlives an unloaded level: entities marked `Persistent`, whether or not they belong to a
//! level, and the members of other levels with the hierarchy they had among themselves.

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_ecs::ecs::hierarchy::ChildOf;
use regia_scene::level::{
    Level, LevelId, LevelLibrary, LevelMember, LoadMode, Persistent, open_level, unload_level,
};
use regia_scene::prelude::*;

const A: LevelId = LevelId(Guid::from_u128(0xa));
const B: LevelId = LevelId(Guid::from_u128(0xb));

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    for id in [A, B] {
        let world = app.world_mut();
        world
            .resource_mut::<LevelLibrary>()
            .insert(Level::from_scene_file(id, SceneFile::new()));
        open_level(world, id, LoadMode::Additive).expect("open");
    }
    app
}

fn at(x: f32) -> Transform {
    Transform::from_translation(Vec3::new(x, 0.0, 0.0))
}

#[test]
fn a_persistent_entity_of_no_level_outlives_the_level_it_is_parented_in() {
    let mut app = app();
    let world = app.world_mut();
    let vehicle = world.spawn((at(10.0), LevelMember::from_level(A))).id();
    let seat = world.spawn((at(1.0), ChildOf(vehicle))).id();
    let player = world.spawn((at(2.0), Persistent, ChildOf(seat))).id();
    app.update();
    let world = app.world_mut();
    unload_level(world, A).expect("unload");
    assert!(world.get_entity(vehicle).is_err());
    assert!(world.get_entity(seat).is_err());
    assert!(world.get::<ChildOf>(player).is_none());
    assert_eq!(
        world.get::<Transform>(player).expect("alive").translation,
        Vec3::new(13.0, 0.0, 0.0),
        "it keeps its world pose"
    );
}

/// Only the topmost survivor leaves the dying entity: what hangs below it stays below it, in
/// whatever order the world lists the survivors.
#[test]
fn survivors_keep_the_hierarchy_they_have_among_themselves() {
    for child_first in [true, false] {
        let mut app = app();
        let world = app.world_mut();
        let ground = world.spawn((at(10.0), LevelMember::from_level(A))).id();
        let (child, parent) = if child_first {
            let child = world.spawn_empty().id();
            (child, world.spawn_empty().id())
        } else {
            let parent = world.spawn_empty().id();
            (world.spawn_empty().id(), parent)
        };
        for entity in if child_first {
            [child, parent]
        } else {
            [parent, child]
        } {
            let (x, above) = if entity == child {
                (1.0, parent)
            } else {
                (2.0, ground)
            };
            world
                .entity_mut(entity)
                .insert((at(x), LevelMember::from_level(B), ChildOf(above)));
        }
        app.update();
        let world = app.world_mut();
        unload_level(world, A).expect("unload");
        assert_eq!(
            world.get::<ChildOf>(child).map(ChildOf::parent),
            Some(parent),
            "child first {child_first}"
        );
        assert!(world.get::<ChildOf>(parent).is_none());
        assert_eq!(world.get::<Transform>(child).expect("child").translation.x, 1.0);
        assert_eq!(
            world.get::<Transform>(parent).expect("parent").translation.x,
            12.0
        );
    }
}
