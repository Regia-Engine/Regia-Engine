// SPDX-License-Identifier: MPL-2.0
//! `CookedScene::spawn_range` names every entity it spawned, also when a prefab nests the same
//! inner prefab more than once and when an instance adds a child that is a prefab itself.

use std::collections::BTreeSet;

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_ecs::prelude::Entity;
use regia_scene::cooked::{SpawnedRange, cook_scene};
use regia_scene::format::{PrefabInstanceData, SceneAssetRef};
use regia_scene::level::{LevelId, LevelMember};
use regia_scene::prefab::{NestedPrefab, PrefabLibrary, PrefabTemplate, TemplateEntity};
use regia_scene::prelude::*;

const LEVEL: LevelId = LevelId(Guid::from_u128(0x1e));
/// A root and one child.
const LAMP: Guid = Guid::from_u128(0xfab_0001);
/// A root and two children, each an instance of `LAMP`.
const ROOM: Guid = Guid::from_u128(0xfab_0002);

fn template(asset: Guid, children: &[Option<Guid>]) -> PrefabTemplate {
    let entity = |i: usize, nested: Option<Guid>| TemplateEntity {
        local_id: Guid::from_u128((asset.as_u128() << 32) + i as u128),
        name: None,
        parent: (i > 0).then_some(0),
        components: Vec::new(),
        nested: nested.map(|inner| NestedPrefab {
            asset: inner,
            instance: PrefabInstanceData::plain(SceneAssetRef::new(inner)),
        }),
    };
    let mut entities = vec![entity(0, None)];
    entities.extend(children.iter().enumerate().map(|(i, n)| entity(i + 1, *n)));
    PrefabTemplate {
        asset,
        entities,
        warnings: Vec::new(),
    }
}

/// Spawns one record with `instance`, compares the returned list with the world and returns the
/// range.
fn check(instance: &str, count: usize) -> SpawnedRange {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    let mut library = PrefabLibrary::new();
    library.insert(template(LAMP, &[None]));
    library.insert(template(ROOM, &[Some(LAMP), Some(LAMP)]));
    app.insert_resource(library);
    let text = format!(
        "SceneFile(format_version: {SCENE_FORMAT_VERSION}, entities: [(guid: \"{}\", components: {{}}, prefab_instance: {instance})], resources: {{}})",
        Guid::from_u128(0x1)
    );
    let file = SceneFile::from_ron_str(&text).expect("scene");
    let (cooked, warnings) = cook_scene(app.world(), &file).expect("cook");
    assert_eq!(warnings, Vec::<String>::new());
    let opts = SpawnOptions {
        level: Some(LEVEL),
        ..SpawnOptions::default()
    };
    let spawned = cooked
        .spawn_range(app.world_mut(), 0..1, &opts, &|t| t)
        .expect("spawn");
    assert_eq!(spawned.scene.warnings, Vec::<String>::new());
    let world = app.world_mut();
    let live: BTreeSet<Entity> = world
        .query_filtered::<Entity, With<LevelMember>>()
        .iter(world)
        .collect();
    assert_eq!(live.len(), count);
    let listed: BTreeSet<Entity> = spawned.entities.iter().copied().collect();
    assert_eq!(listed.len(), spawned.entities.len(), "nothing is listed twice");
    assert_eq!(listed, live);
    spawned
}

#[test]
fn both_copies_of_a_prefab_nested_twice_are_listed() {
    // The record, the room and its two children, and the root and child of each lamp under them.
    let spawned = check(&format!("Some((prefab: \"asset:{ROOM}\"))"), 8);
    assert_eq!(spawned.scene.entities, 8);
}

#[test]
fn the_inside_of_an_added_child_that_is_a_prefab_is_listed() {
    let added = |id: u128| {
        format!(
            "(guid: \"{}\", components: {{}}, prefab_instance: Some((prefab: \"asset:{LAMP}\")))",
            Guid::from_u128(id)
        )
    };
    // The record, the lamp's root and child, and the same three for each added lamp.
    check(
        &format!(
            "Some((prefab: \"asset:{LAMP}\", added_children: [{}, {}]))",
            added(0x21),
            added(0x22)
        ),
        9,
    );
}
