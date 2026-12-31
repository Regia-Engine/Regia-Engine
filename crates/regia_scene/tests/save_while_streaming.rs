// SPDX-License-Identifier: MPL-2.0
//! Saving a level while streaming runs and while the floating origin has moved: the file holds
//! neither the runtime's markers nor local-space positions.

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::Vec3;
use regia_ecs::ecs::hierarchy::ChildOf;
use regia_scene::components::EntityGuid;
use regia_scene::level::{
    Level, LevelId, LevelLibrary, LevelMember, LoadMode, UnshiftedLevelSpawn, open_level, snapshot_level,
    unload_level,
};
use regia_scene::prelude::*;
use regia_scene::stream_grid::CellCoord;
use regia_scene::streaming::{CellMember, CellRenderHidden, OriginOffset, StreamFrozen, StreamGuarded};

const LEVEL: LevelId = LevelId(Guid::from_u128(0x1e));
const TRANSFORM: &str = "regia_scene::transform::Transform";
const ROOT: u128 = 0x10;
const CHILD: u128 = 0x11;
/// A `Transform`-less root group: its children carry world meters.
const GROUP: u128 = 0x20;
const GROUP_CHILD: u128 = 0x21;

fn record(id: u128, parent: Option<u128>, at: Option<[f32; 3]>) -> String {
    let parent = parent
        .map(|p| format!("parent: Some(\"{}\"),", Guid::from_u128(p)))
        .unwrap_or_default();
    let transform = at
        .map(|[x, y, z]| format!("\"{TRANSFORM}\": (translation: ({x:?}, {y:?}, {z:?}))"))
        .unwrap_or_default();
    format!(
        "(guid: \"{}\", {parent} components: {{ {transform} }}),",
        Guid::from_u128(id)
    )
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let text = format!(
        "SceneFile(format_version: {SCENE_FORMAT_VERSION}, entities: [{}{}{}{}], resources: {{}})",
        record(ROOT, None, Some([10.0, 2.0, 3.0])),
        record(CHILD, Some(ROOT), Some([1.0, 0.0, 0.0])),
        record(GROUP, None, None),
        record(GROUP_CHILD, Some(GROUP), Some([7.0, 0.0, -5.0])),
    );
    let level = Level::from_ron_str(LEVEL, &text).expect("level");
    app.world_mut().resource_mut::<LevelLibrary>().insert(level);
    app
}

/// The saved translation of an entity of the level, read by a fresh app whose origin never moved.
fn saved(app: &mut App, id: u128) -> Vec3 {
    let level = snapshot_level(app.world_mut(), LEVEL).expect("snapshot");
    let mut fresh = App::new();
    fresh.add_plugins(regia_scene::ScenePlugin);
    fresh.world_mut().resource_mut::<LevelLibrary>().insert(level);
    open_level(fresh.world_mut(), LEVEL, LoadMode::Replace).expect("opens");
    let entity = live(&mut fresh, id);
    fresh
        .world()
        .get::<Transform>(entity)
        .expect("transform")
        .translation
}

fn live(app: &mut App, id: u128) -> Entity {
    let world = app.world_mut();
    let mut query = world.query::<(Entity, &EntityGuid)>();
    query
        .iter(world)
        .find(|(_, g)| g.0 == Guid::from_u128(id))
        .map(|(e, _)| e)
        .expect("alive")
}

#[test]
fn the_streaming_runtime_s_markers_are_not_saved() {
    let mut app = app();
    open_level(app.world_mut(), LEVEL, LoadMode::Replace).expect("open");
    let root = live(&mut app, ROOT);
    app.world_mut().entity_mut(root).insert((
        CellMember(CellCoord::new(1, 2)),
        StreamFrozen,
        StreamGuarded,
        CellRenderHidden,
    ));
    let level = snapshot_level(app.world_mut(), LEVEL).expect("snapshot");
    let record = level
        .scene
        .entities
        .iter()
        .find(|e| e.guid == Guid::from_u128(ROOT))
        .expect("saved");
    let paths: Vec<&str> = record.components.keys().map(String::as_str).collect();
    assert_eq!(paths, [TRANSFORM]);
}

#[test]
fn a_save_under_a_moved_origin_writes_world_meters() {
    let mut app = app();
    app.insert_resource(OriginOffset([4096.0, 0.0, -2048.0]));
    open_level(app.world_mut(), LEVEL, LoadMode::Replace).expect("open");
    let root = live(&mut app, ROOT);
    assert_eq!(
        app.world().get::<Transform>(root).expect("transform").translation,
        Vec3::new(-4086.0, 2.0, 2051.0),
        "the live root is in local space"
    );
    assert_eq!(saved(&mut app, ROOT), Vec3::new(10.0, 2.0, 3.0));
    assert_eq!(
        saved(&mut app, CHILD),
        Vec3::X,
        "a child is relative to its parent"
    );
    assert_eq!(
        saved(&mut app, GROUP_CHILD),
        Vec3::new(7.0, 0.0, -5.0),
        "a transform-less root passes the origin's frame down"
    );

    // Save, unload and open again: nothing drifts.
    let level = snapshot_level(app.world_mut(), LEVEL).expect("snapshot");
    unload_level(app.world_mut(), LEVEL).expect("unload");
    app.world_mut().resource_mut::<LevelLibrary>().insert(level);
    open_level(app.world_mut(), LEVEL, LoadMode::Replace).expect("open again");
    assert_eq!(saved(&mut app, ROOT), Vec3::new(10.0, 2.0, 3.0));
    assert_eq!(saved(&mut app, GROUP_CHILD), Vec3::new(7.0, 0.0, -5.0));
}

/// What the load does not shift the save must not shift back: a level spawned under a caller's
/// frame, and an entity below a parent of another level.
#[test]
fn positions_the_origin_does_not_own_are_saved_as_they_are() {
    let mut app = app();
    app.insert_resource(OriginOffset([4096.0, 0.0, -2048.0]));
    app.world_mut()
        .get_resource_or_init::<UnshiftedLevelSpawn>()
        .hold(LEVEL);
    open_level(app.world_mut(), LEVEL, LoadMode::Replace).expect("open");
    assert_eq!(
        saved(&mut app, ROOT),
        Vec3::new(10.0, 2.0, 3.0),
        "spawned unshifted, saved unshifted"
    );

    // The next open of the same level holds nothing, so its roots are in local space again.
    open_level(app.world_mut(), LEVEL, LoadMode::Replace).expect("reload");
    assert_eq!(saved(&mut app, ROOT), Vec3::new(10.0, 2.0, 3.0));
    let frame = app
        .world_mut()
        .spawn(Transform::from_translation(Vec3::new(1.0, 1.0, 1.0)))
        .id();
    app.world_mut().spawn((
        EntityGuid(Guid::from_u128(0x30)),
        LevelMember::from_level(LEVEL),
        Transform::from_translation(Vec3::Y),
        ChildOf(frame),
    ));
    assert_eq!(saved(&mut app, 0x30), Vec3::Y);
}
