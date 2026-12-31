// SPDX-License-Identifier: MPL-2.0
//! Saving immediately after opening must retain the complete authored component map.

use std::fs;
use std::path::Path;

use regia_app::App;
use regia_core::id::Guid;
use regia_render::DirectionalLight;
use regia_scene::prelude::{EntityGuid, LevelMember, Name, Transform};
use regia_scene::spawn::UnregisteredComponents;
use regia_terrain::water_body::WaterBody;

use crate::level_io::{self, OpenLevel};

const GAME: &str = "example_game::Tide";

fn editor() -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    level_io::prepare_level_world(app.world_mut());
    let open = level_io::new_level(app.world_mut());
    app.insert_resource(open);
    app
}

fn author(path: &Path) {
    let mut app = editor();
    app.register_type::<DirectionalLight>()
        .register_type::<WaterBody>();
    let world = app.world_mut();
    let open = world.resource::<OpenLevel>().clone();
    world.spawn((
        EntityGuid(Guid::new_random()),
        LevelMember::from_level(open.id),
        Name::new("Coast"),
        Transform::default(),
        DirectionalLight::default(),
        WaterBody::default(),
        UnregisteredComponents([(GAME.to_owned(), "(height: 7.25)".to_owned())].into()),
    ));
    level_io::save_level_file(world, &open, path).expect("write fixture");
    let text = fs::read_to_string(path).expect("fixture");
    for key in ["DirectionalLight", "WaterBody", GAME] {
        assert!(text.contains(key), "{key} absent from fixture");
    }
}

fn round_trip(save: impl FnOnce(&mut App, &Path)) {
    let root = regia_test_utils::unique_temp_dir("save-loss");
    let path = root.join("coast.level.ron");
    author(&path);
    let before = fs::read_to_string(&path).expect("before");
    let mut app = editor();
    save(&mut app, &path);
    assert_eq!(fs::read_to_string(&path).expect("after"), before);
    fs::remove_dir_all(root).expect("cleanup");
}

fn save(app: &mut App) {
    crate::agent_ext::editor_save_level(app.world_mut(), &serde_json::json!({})).expect("editor.save_level");
}

#[test]
fn immediate_save() {
    round_trip(|app, path| {
        let open = level_io::open_level_file(app.world_mut(), path).expect("open");
        app.insert_resource(open);
        save(app);
    });
}

#[test]
fn immediate_save_keeps_unreadable_ordinal_and_required_velocity() {
    use regia_physics::physics2d::{RigidBody2d, Velocity2d};
    use regia_scene::components::CreationOrdinal;
    use regia_scene::format::SceneFile;

    let root = regia_test_utils::unique_temp_dir("save-required");
    let path = root.join("body.level.ron");
    let ordinal = std::any::type_name::<CreationOrdinal>();
    let velocity = std::any::type_name::<Velocity2d>();
    let body = std::any::type_name::<RigidBody2d>();
    let guid = Guid::new_random();
    let file = SceneFile::from_ron_str(&format!(
        r#"(format_version: 1, entities: [(guid: "{guid}", components: {{
            "{ordinal}": ("42"),
            "{body}": (gravity_scale: 2.0),
            "{velocity}": (angular: "fast"),
        }})])"#
    ))
    .expect("parse");
    fs::write(&path, file.to_ron_string().expect("fixture")).expect("write");
    let mut app = editor();
    app.register_type::<RigidBody2d>().register_type::<Velocity2d>();
    let open = level_io::open_level_file(app.world_mut(), &path).expect("open");
    app.insert_resource(open);
    let world = app.world_mut();
    let (entity, loaded, automatic) = world
        .query::<(regia_ecs::prelude::Entity, &RigidBody2d, &Velocity2d)>()
        .iter(world)
        .next()
        .expect("body supplies velocity");
    assert_eq!(loaded.gravity_scale, 2.0);
    assert_eq!(*automatic, Velocity2d::default());
    save(&mut app);
    let read = || SceneFile::from_ron_str(&fs::read_to_string(&path).expect("read")).expect("saved");
    let saved = read();
    for key in [ordinal, velocity] {
        assert_eq!(
            saved.entities[0].components[key].get_ron(),
            file.entities[0].components[key].get_ron()
        );
    }
    assert!(app.world().get::<CreationOrdinal>(entity).is_none());

    app.world_mut()
        .get_mut::<Velocity2d>(entity)
        .expect("velocity")
        .angular = 7.0;
    save(&mut app);
    let edited = read();
    assert!(edited.entities[0].components[velocity].get_ron().contains("7.0"));
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn additive() {
    round_trip(|app, path| {
        let doc = level_io::open_level_document(app.world_mut(), path).expect("additive");
        level_io::save_level_document(app.world_mut(), doc.id).expect("save document");
    });
}

#[test]
fn folder() {
    use regia_scene::level_dir::split_level_file;

    round_trip(|app, path| {
        let dir = path.with_file_name("folder.level.d");
        let files = split_level_file(path, &dir).expect("split").written;
        let read = || {
            files
                .iter()
                .map(|p| fs::read(p).expect("part"))
                .collect::<Vec<_>>()
        };
        let before = read();
        let open = level_io::open_level_file(app.world_mut(), &dir).expect("open folder");
        app.insert_resource(open);
        save(app);
        assert_eq!(read(), before);
        // The dirty tracker can leave every file untouched even when the world lost data.
        // Force a full serialization of the same open folder as well.
        let open = app.world().resource::<OpenLevel>().clone();
        level_io::save_level_file(app.world_mut(), &open, path).expect("save as single file");
    });
}

#[test]
fn prefab_instance() {
    use regia_ecs::reflect::AppTypeRegistry;
    use regia_scene::format::{PrefabInstanceData, SceneAssetRef, SceneEntity, SceneFile};
    use regia_scene::prefab::{PrefabLibrary, PrefabTemplate};

    let root = regia_test_utils::unique_temp_dir("save-loss-prefab");
    let path = root.join("instance.level.ron");
    author(&path);
    let mut file = SceneFile::from_ron_str(&fs::read_to_string(&path).expect("fixture")).expect("parse");
    let asset = Guid::new_random();
    let local = Guid::new_random();
    let mut template = SceneFile::new();
    template.entities.push(SceneEntity {
        guid: local,
        ..Default::default()
    });
    let mut app = editor();
    let registry = app.world().resource::<AppTypeRegistry>().clone();
    let baked = PrefabTemplate::from_scene_file(asset, &template, &registry.read()).expect("bake");
    app.world_mut().resource_mut::<PrefabLibrary>().insert(baked);

    // The added child belongs to the level. Its values must survive real instantiation.
    let mut child = file.entities[0].clone();
    child.guid = Guid::new_random();
    child.parent = Some(local);
    let mut instance = PrefabInstanceData::plain(SceneAssetRef(asset));
    instance.added_children.push(child);
    file.entities[0].prefab_instance = Some(instance);
    let before = file.to_ron_string().expect("instance");
    fs::write(&path, &before).expect("write");
    let open = level_io::open_level_file(app.world_mut(), &path).expect("open instance");
    app.insert_resource(open);
    let world = app.world_mut();
    assert_eq!(
        world
            .query::<&regia_scene::prefab::PrefabInstance>()
            .iter(world)
            .count(),
        1
    );
    save(&mut app);
    assert_eq!(fs::read_to_string(path).expect("after"), before);
    fs::remove_dir_all(root).expect("cleanup");
}

fn startup() -> (App, std::path::PathBuf) {
    let root = regia_test_utils::unique_temp_dir("save-loss-start");
    crate::project::set_recent_file_for_tests(root.join("recent.txt"));
    fs::create_dir(root.join("assets")).expect("assets");
    fs::write(
        root.join("Regia.toml"),
        "[project]\nname = \"Coast\"\nstartup_level = \"coast.level.ron\"\n",
    )
    .expect("manifest");
    let path = root.join("assets/coast.level.ron");
    author(&path);
    let mut app = editor();
    let opened = crate::project_upgrade::open_initial_project(app.world_mut(), &root).expect("project");
    assert!(opened.warning.is_none(), "{:?}", opened.warning);
    assert_eq!(app.world().resource::<OpenLevel>().path.as_ref(), Some(&path));
    (app, root)
}

#[test]
fn startup_save() {
    let (mut app, root) = startup();
    let path = root.join("assets/coast.level.ron");
    let before = fs::read_to_string(&path).expect("before");
    crate::agent_ext::install(app.world_mut());
    save(&mut app);
    assert_eq!(fs::read_to_string(path).expect("after"), before);
    drop(app);
    fs::remove_dir_all(root).expect("cleanup");
}

#[test]
fn coedit_restore() {
    use crate::collab::coedit::{EditWorld, ecs::EcsEditWorld, frame::Document};

    round_trip(|app, path| {
        let open = level_io::open_level_file(app.world_mut(), path).expect("open");
        let document = Document {
            project: "Coast".into(),
            level: open.id.0.to_string(),
        };
        app.insert_resource(open);
        let mut edit = EcsEditWorld(app.world_mut());
        let snapshot = edit.snapshot().expect("snapshot");
        edit.restore(&snapshot, &document).expect("restore");
        save(app);
    });
}

#[test]
fn autosave_recovery() {
    round_trip(|app, path| {
        let root = path.parent().expect("root");
        let open = level_io::open_level_file(app.world_mut(), path).expect("open");
        let autosave = crate::autosave::write_autosave(app.world_mut(), &open, root).expect("autosave");
        assert_eq!(
            fs::read(&autosave).expect("autosave"),
            fs::read(path).expect("original")
        );
        let candidate = crate::autosave::recovery_candidates(root)
            .pop()
            .expect("candidate");
        let mut recovered = crate::autosave::restore_autosave(app.world_mut(), &candidate).expect("recover");
        recovered.path = Some(path.to_owned());
        app.insert_resource(recovered);
        save(app);
    });
}

#[test]
fn undo_delete() {
    use crate::command::{DespawnEntities, EditorCommand};
    use regia_ecs::prelude::Entity;

    round_trip(|app, path| {
        let open = level_io::open_level_file(app.world_mut(), path).expect("open");
        app.insert_resource(open);
        let world = app.world_mut();
        let (entity, _) = world
            .query::<(Entity, &EntityGuid)>()
            .iter(world)
            .next()
            .expect("coast");
        let mut delete = DespawnEntities {
            entities: vec![entity.to_bits()],
            snapshot: None,
        };
        delete.apply(world);
        assert!(world.get_entity(entity).is_err());
        delete.revert(world);
        save(app);
    });
}

#[test]
fn startup_has_live_sun_and_water_before_agent_install() {
    let (mut app, root) = startup();
    let world = app.world_mut();
    let (sun, water, kept) = world
        .query::<(&DirectionalLight, &WaterBody, &UnregisteredComponents)>()
        .iter(world)
        .next()
        .expect("live level components");
    assert_eq!(sun, &DirectionalLight::default());
    assert_eq!(water, &WaterBody::default());
    assert_eq!(kept.0.len(), 1);
    assert_eq!(kept.0[GAME], "(height: 7.25)");
    drop(app);
    fs::remove_dir_all(root).expect("cleanup");
}
