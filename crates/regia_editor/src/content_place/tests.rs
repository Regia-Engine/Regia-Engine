// SPDX-License-Identifier: MPL-2.0
//! Place at the click, replace with an asset, and the drop modifiers (ADR-14938).

use std::path::{Path, PathBuf};

use regia_app::prelude::App;
use regia_scene::prelude::Name;
use serde_json::json;

use super::*;
use crate::command::{UndoStack, redo_world, undo_world};

mod watcher {
    use regia_ecs::prelude::*;

    /// A component naming another entity by guid text, like a gameplay target field.
    #[derive(Component, Reflect, Default)]
    #[reflect(Component, Default)]
    pub(super) struct Watcher {
        pub(super) target: String,
    }
}
use watcher::Watcher;

/// A project with `assets/props/` and a large triangle mesh `assets/props/{name}.gltf` lying in
/// the z = 0 plane around the origin (x and y from -50 to 50), facing +Z.
fn project(label: &str) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(label);
    std::fs::create_dir_all(root.join("assets/props")).expect("assets");
    root
}

fn write_mesh(root: &Path, name: &str) -> String {
    let dir = root.join("assets/props");
    let mut bin = Vec::new();
    for value in [-50.0f32, -50.0, 0.0, 50.0, -50.0, 0.0, 0.0, 50.0, 0.0] {
        bin.extend(value.to_le_bytes());
    }
    for index in [0u32, 1, 2] {
        bin.extend(index.to_le_bytes());
    }
    let bin_name = format!("{name}.bin");
    std::fs::write(dir.join(&bin_name), &bin).expect("bin");
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],
"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}},"indices":1}}]}}],
"buffers":[{{"uri":"{bin_name}","byteLength":{len}}}],
"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":36}},{{"buffer":0,"byteOffset":36,"byteLength":12}}],
"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[-50,-50,0],"max":[50,50,0]}},
{{"bufferView":1,"componentType":5125,"count":3,"type":"SCALAR"}}]}}"#,
        len = bin.len()
    );
    std::fs::write(dir.join(format!("{name}.gltf")), json).expect("gltf");
    format!("assets/props/{name}.gltf")
}

/// A prefab with a root and one member child.
fn write_prefab(root: &Path, stem: &str) -> String {
    let text = r#"( format_version: 1, entities: [
        ( guid: "8b6f2a11-0000-4000-8000-000000000001", name: "Root",
          components: { "regia_scene::transform::Transform": () } ),
        ( guid: "8b6f2a11-0000-4000-8000-000000000002", name: "Child", parent: Some("8b6f2a11-0000-4000-8000-000000000001"),
          components: { "regia_scene::transform::Transform": ( translation: (0.0, 1.0, 0.0) ) } ),
    ] )"#;
    std::fs::write(root.join(format!("assets/props/{stem}.prefab.ron")), text).expect("prefab");
    format!("assets/props/{stem}.prefab.ron")
}

fn app(root: &Path) -> App {
    let mut app = App::new();
    app.add_plugins(regia_scene::ScenePlugin);
    app.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    crate::mesh_source::register_level_types(app.world_mut());
    app.register_type::<Watcher>();
    let open = crate::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    app.insert_resource(UndoStack::new());
    app
}

/// One editor frame's worth of transform propagation and mesh resolution, so rays hit what
/// was just placed.
fn settle(world: &mut World) {
    regia_scene::prelude::propagate_transforms(world);
    crate::mesh_source::resolve_mesh_sources(world);
    regia_scene::prelude::propagate_transforms(world);
    crate::mesh_source::resolve_mesh_sources(world);
}

fn depth(world: &World) -> usize {
    world.resource::<UndoStack>().undo_depth()
}

fn plain(world: &mut World, name: &str, at: Vec3) -> Entity {
    let guid = Guid::new_random();
    let mut spawn =
        SpawnEntities::new_entity(world, guid, name, Transform::from_translation(at)).expect("spawn");
    spawn.apply(world);
    entity_of_guid(world, guid).expect("spawned")
}

fn guid(world: &World, entity: Entity) -> Guid {
    world.get::<EntityGuid>(entity).expect("guid").0
}

fn by_guid(world: &mut World, id: Guid) -> Option<Entity> {
    entity_of_guid(world, id)
}

fn parent(world: &World, entity: Entity) -> Option<Entity> {
    world.get::<ChildOf>(entity).map(ChildOf::parent)
}

/// An aim straight down -Z through `(x, y)`, from z = 10.
fn aim_at(x: f32, y: f32) -> ViewportDropAim {
    ViewportDropAim {
        origin: Vec3::new(x, y, 10.0),
        direction: Vec3::NEG_Z,
        target_depth: 4.0,
    }
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let handler = methods()
        .into_iter()
        .find(|(schema, _)| schema.name == name)
        .map(|(_, handler)| handler)
        .expect("method registered");
    handler(world, &params)
}

#[test]
fn giz_06_place_at_click_one_undo_step() {
    let root = project("giz06-place");
    let floor = write_mesh(&root, "floor");
    let crate_mesh = write_mesh(&root, "crate");
    let mut app = app(&root);
    let world = app.world_mut();
    // A floor to click on, then settle so the ray hits it.
    place_asset(world, &root, &floor, Vec3::ZERO, None).expect("floor");
    settle(world);
    let before = depth(world);

    // The click hits the floor at z = 0; a miss would land at the target depth (z = 6).
    let (placed, at) = place_at_aim(world, &root, &crate_mesh, aim_at(3.0, 2.0), None).expect("place");
    assert!((at - Vec3::new(3.0, 2.0, 0.0)).length() < 1.0e-3, "{at}");
    let translation = world.get::<Transform>(placed).expect("transform").translation;
    assert!((translation - at).length() < 1.0e-4, "{translation}");
    assert_eq!(
        world.get::<MeshSource>(placed).map(|m| m.mesh.clone()),
        Some(crate_mesh.clone())
    );
    assert!(parent(world, placed).is_none(), "the level root by default");
    assert_eq!(depth(world), before + 1, "one undo step");
    let placed_guid = guid(world, placed);

    assert!(undo_world(world));
    assert!(by_guid(world, placed_guid).is_none(), "undo removes it");
    assert!(redo_world(world));
    let again = by_guid(world, placed_guid).expect("redo restores it");
    assert!((world.get::<Transform>(again).expect("t").translation - at).length() < 1.0e-4);

    // A prefab through the same entry point is one step too.
    let prefab = write_prefab(&root, "barrel");
    let before = depth(world);
    let (instance, _) = place_at_aim(world, &root, &prefab, aim_at(-2.0, 1.0), None).expect("prefab");
    assert!(world.get::<PrefabInstance>(instance).is_some());
    assert_eq!(depth(world), before + 1);
    assert!(undo_world(world));
    assert!(world.get_entity(instance).is_err());

    // A material is not placeable.
    let err = place_asset(world, &root, "assets/props/paint.material.ron", Vec3::ZERO, None)
        .expect_err("material is refused");
    assert_eq!(err.code, "place_not_placeable");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn giz_06_place_menu_and_agent_place() {
    let root = project("giz06-agent-place");
    let mesh = write_mesh(&root, "rock");
    let mut app = app(&root);
    let world = app.world_mut();

    // No path and no Content Browser selection.
    let err = call(world, "editor.place_asset", json!({})).expect_err("no asset is refused");
    assert!(format!("{err:?}").contains("place_no_asset"), "{err:?}");
    // The Content Browser's selected asset is the default.
    world
        .get_resource_or_insert_with(crate::content_actions::ContentSelection::default)
        .set(vec![mesh.clone()]);
    assert_eq!(selected_asset(world), Some(mesh.clone()));
    let before = depth(world);
    let out = call(world, "editor.place_asset", json!({ "view": "front" })).expect("place");
    assert_eq!(out["path"], json!(mesh));
    assert_eq!(depth(world), before + 1);
    let entity = crate::command::entity_from_bits(out["entity"].as_u64().expect("entity")).expect("bits");
    assert!(world.get::<MeshSource>(entity).is_some());
    // A path outside assets/ is refused.
    assert!(call(world, "editor.place_asset", json!({ "path": "../x.gltf" })).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn giz_06_replace_keeps_transform_parent_folder_guid_and_reports_broken_refs() {
    let root = project("giz06-replace");
    let prefab = write_prefab(&root, "crate");
    let box_mesh = write_mesh(&root, "box");
    let mut app = app(&root);
    let world = app.world_mut();

    // O1: a prefab instance under a shelf, with a user child K. O2: a prefab instance at the
    // root in an Outliner folder.
    let shelf = plain(world, "Shelf", Vec3::new(10.0, 0.0, 0.0));
    let o1 = place_asset(world, &root, &prefab, Vec3::new(12.0, 1.0, 0.0), Some(shelf)).expect("o1");
    let o2 = place_asset(world, &root, &prefab, Vec3::new(-4.0, 0.0, 3.0), None).expect("o2");
    world.entity_mut(o2).insert(EditorFolder {
        path: "Props/Small".to_string(),
    });
    let k = plain(world, "Lamp", Vec3::ZERO);
    let mut reparent = Reparent::capture(world, k, Some(o1));
    reparent.apply(world);
    // A watcher naming O1's prefab member, which the replace removes.
    let member = subtree(world, o1)
        .into_iter()
        .find(|e| world.get::<PrefabLink>(*e).is_some())
        .expect("member");
    let member_guid = guid(world, member);
    let watcher_entity = plain(world, "Watcher", Vec3::ZERO);
    world.entity_mut(watcher_entity).insert(Watcher {
        target: member_guid.to_string(),
    });
    let o1_guid = guid(world, o1);
    let o2_guid = guid(world, o2);
    let o1_local = *world.get::<Transform>(o1).expect("t1");
    let o2_local = *world.get::<Transform>(o2).expect("t2");
    let before = depth(world);

    let report = replace_with_asset(world, &root, &box_mesh, &[o1, o2]).expect("replace");
    assert_eq!(depth(world), before + 1, "one undo step");
    assert_eq!(report.replaced.len(), 2);
    assert!(report.replaced.iter().all(|r| r.guid_kept));
    let n1 = by_guid(world, o1_guid).expect("n1");
    let n2 = by_guid(world, o2_guid).expect("n2");
    assert_ne!(n1, o1);
    assert_eq!(
        world.get::<MeshSource>(n1).map(|m| m.mesh.clone()),
        Some(box_mesh.clone())
    );
    assert!(world.get::<PrefabInstance>(n1).is_none());
    assert_eq!(*world.get::<Transform>(n1).expect("n1 t"), o1_local);
    assert_eq!(*world.get::<Transform>(n2).expect("n2 t"), o2_local);
    assert_eq!(parent(world, n1), Some(shelf), "parent kept");
    assert!(parent(world, n2).is_none());
    assert_eq!(
        world.get::<EditorFolder>(n2).map(|f| f.path.clone()),
        Some("Props/Small".to_string()),
        "folder kept"
    );
    assert_eq!(
        parent(world, k),
        Some(n1),
        "the user child moves to the new entity"
    );
    assert!(world.get_entity(member).is_err());
    assert_eq!(report.broken.len(), 1, "{:?}", report.broken);
    let broken = &report.broken[0];
    assert_eq!(broken.entity, watcher_entity.to_bits());
    assert_eq!(broken.name.as_deref(), Some("Watcher"));
    assert!(broken.component.ends_with("Watcher"), "{}", broken.component);
    assert_eq!(broken.guid, member_guid);
    let selection = world.resource::<Selection>().entities().to_vec();
    assert_eq!(selection, vec![n1, n2]);

    // Undo restores both instances, their member and the child's parent in one step.
    assert!(undo_world(world));
    let r1 = by_guid(world, o1_guid).expect("o1 back");
    let r2 = by_guid(world, o2_guid).expect("o2 back");
    assert!(world.get::<PrefabInstance>(r1).is_some());
    assert!(world.get::<MeshSource>(r1).is_none());
    assert_eq!(parent(world, r1), Some(shelf));
    assert_eq!(parent(world, k), Some(r1));
    assert!(world.get::<EditorFolder>(r2).is_some());
    assert!(by_guid(world, member_guid).is_some(), "the member is back");
    assert!(broken_refs(world, &HashSet::from([member_guid])).is_empty());

    // Redo swaps again.
    assert!(redo_world(world));
    let n1 = by_guid(world, o1_guid).expect("n1 again");
    assert!(world.get::<MeshSource>(n1).is_some());
    assert_eq!(parent(world, n1), Some(shelf));
    assert_eq!(parent(world, k), Some(n1));

    // A mesh replaced by a prefab: the instance root takes the guid, parent and transform.
    let before = depth(world);
    let report = replace_with_asset(world, &root, &prefab, &[n1]).expect("back to prefab");
    assert_eq!(depth(world), before + 1);
    assert!(report.broken.is_empty(), "{:?}", report.broken);
    let p1 = by_guid(world, o1_guid).expect("p1");
    assert!(world.get::<PrefabInstance>(p1).is_some());
    assert_eq!(parent(world, p1), Some(shelf));
    assert_eq!(*world.get::<Transform>(p1).expect("p1 t"), o1_local);
    assert_eq!(parent(world, k), Some(p1));
    assert!(undo_world(world));
    let m1 = by_guid(world, o1_guid).expect("mesh back");
    assert!(world.get::<MeshSource>(m1).is_some());
    assert!(world.get::<PrefabInstance>(m1).is_none());
    assert!(redo_world(world));
    let p1 = by_guid(world, o1_guid).expect("p1 again");
    assert!(world.get::<PrefabInstance>(p1).is_some());
    assert_eq!(parent(world, p1), Some(shelf));

    // A prefab member cannot be replaced on its own; nothing selected is refused.
    let member = subtree(world, p1)
        .into_iter()
        .find(|e| world.get::<PrefabLink>(*e).is_some())
        .expect("member");
    let err = replace_with_asset(world, &root, &box_mesh, &[member]).expect_err("prefab member is refused");
    assert_eq!(err.code, "replace_prefab_member");
    let err = replace_with_asset(world, &root, &box_mesh, &[]).expect_err("empty selection is refused");
    assert_eq!(err.code, "replace_no_selection");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn giz_06_replace_from_the_agent() {
    let root = project("giz06-agent-replace");
    let a = write_mesh(&root, "a");
    let b = write_mesh(&root, "b");
    let mut app = app(&root);
    let world = app.world_mut();
    let old = place_asset(world, &root, &a, Vec3::new(1.0, 2.0, 3.0), None).expect("old");
    let old_guid = guid(world, old);
    world
        .get_resource_or_insert_with(Selection::default)
        .select_only(&[old]);
    let before = depth(world);
    let out = call(world, "editor.replace_with_asset", json!({ "path": b })).expect("replace");
    assert_eq!(depth(world), before + 1);
    assert_eq!(out["replaced"][0]["guid"], json!(old_guid.to_string()));
    assert_eq!(out["replaced"][0]["guid_kept"], json!(true));
    assert_eq!(out["broken_refs"], json!([]));
    let new = by_guid(world, old_guid).expect("new");
    assert_eq!(
        world.get::<MeshSource>(new).map(|m| m.mesh.clone()),
        Some(b.clone())
    );
    // Explicit ids.
    let out = call(
        world,
        "editor.replace_with_asset",
        json!({ "path": a, "entities": [new.to_bits()] }),
    )
    .expect("replace back");
    assert_eq!(out["replaced"][0]["guid_kept"], json!(true));
    world
        .get_resource_or_insert_with(Selection::default)
        .select_only(&[]);
    let err = call(world, "editor.replace_with_asset", json!({ "path": a }))
        .expect_err("empty selection is refused");
    assert!(format!("{err:?}").contains("replace_no_selection"), "{err:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Releases a Content Browser drag of `path` over the viewport with `modifiers` held, at
/// screen point (40, 30).
fn release_drop(world: &mut World, root: &Path, path: &str, modifiers: egui::Modifiers) -> Option<String> {
    let ctx = egui::Context::default();
    ctx.begin_pass(egui::RawInput {
        events: vec![
            egui::Event::ModifiersChanged(modifiers),
            egui::Event::PointerMoved(egui::pos2(40.0, 30.0)),
            egui::Event::PointerButton {
                pos: egui::pos2(40.0, 30.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers,
            },
        ],
        ..Default::default()
    });
    egui::DragAndDrop::set_payload(
        &ctx,
        ContentDrag {
            path: path.to_string(),
            kind: kind_of_path(path),
        },
    );
    let state = crate::content::ContentBrowserState {
        project_root: Some(root.to_path_buf()),
        ..Default::default()
    };
    let mut open = world.resource::<OpenLevel>().clone();
    let toast = crate::content::handle_viewport_drop(&ctx, world, &state, &mut open);
    world.insert_resource(open);
    // Headless passes upload no textures; the delta is dropped on purpose.
    ctx.end_pass().textures_delta.clear();
    toast
}

#[test]
fn giz_15_shift_parents_under_selection() {
    let root = project("giz15-shift");
    let mesh = write_mesh(&root, "cup");
    let prefab = write_prefab(&root, "jar");
    let mut app = app(&root);
    let world = app.world_mut();
    let table = plain(world, "Table", Vec3::new(5.0, 0.0, 0.0));
    world
        .get_resource_or_insert_with(Selection::default)
        .select_only(&[table]);
    world.insert_resource(aim_at(7.0, 1.0));

    // The default stays the level root.
    let before = depth(world);
    let toast = release_drop(world, &root, &mesh, egui::Modifiers::NONE).expect("toast");
    assert!(toast.starts_with("Spawned cup"), "{toast}");
    assert_eq!(depth(world), before + 1);
    let roots: Vec<Entity> = world
        .query::<(Entity, &MeshSource)>()
        .iter(world)
        .map(|(e, _)| e)
        .collect();
    assert_eq!(roots.len(), 1);
    assert!(parent(world, roots[0]).is_none());

    // Shift: under the selected table, at the same world point (local = point - table).
    for path in [&mesh, &prefab] {
        let before = depth(world);
        let toast = release_drop(world, &root, path, egui::Modifiers::SHIFT).expect("toast");
        assert!(toast.contains("under Table"), "{toast}");
        assert_eq!(depth(world), before + 1, "one undo step");
        let children: Vec<Entity> = world
            .get::<Children>(table)
            .map(|c| {
                let c: &[Entity] = c;
                c.to_vec()
            })
            .unwrap_or_default();
        let child = *children.last().expect("a child of the table");
        let local = world.get::<Transform>(child).expect("t").translation;
        assert!(
            (local.x - 2.0).abs() < 1.0e-3 && (local.y - 1.0).abs() < 1.0e-3,
            "{local}"
        );
        assert!(undo_world(world));
        assert!(world.get_entity(child).is_err(), "undo removes the child");
        assert!(redo_world(world));
    }

    // Shift with nothing selected falls back to the root.
    world
        .get_resource_or_insert_with(Selection::default)
        .select_only(&[]);
    let toast = release_drop(world, &root, &mesh, egui::Modifiers::SHIFT).expect("toast");
    assert!(toast.starts_with("Spawned cup"), "{toast}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn giz_15_material_one_slot_vs_whole_object() {
    let root = project("giz15-material");
    let mesh = write_mesh(&root, "panel");
    std::fs::write(root.join("assets/props/paint.material.ron"), b"material").expect("mat");
    let paint = "assets/props/paint.material.ron";
    let mut app = app(&root);
    let world = app.world_mut();
    // An object: a rack with two panels, one at the origin and one far to the side.
    let rack = plain(world, "Rack", Vec3::ZERO);
    let near = place_asset(world, &root, &mesh, Vec3::ZERO, Some(rack)).expect("near");
    let far = place_asset(world, &root, &mesh, Vec3::new(500.0, 0.0, -1.0), Some(rack)).expect("far");
    settle(world);
    world.insert_resource(aim_at(1.0, 1.0));
    let material = |world: &World, e: Entity| world.get::<MeshSource>(e).map(|m| m.material.clone());

    // Default: the hit mesh only.
    let before = depth(world);
    let toast = release_drop(world, &root, paint, egui::Modifiers::NONE).expect("toast");
    assert_eq!(toast, format!("Assigned {paint}"));
    assert_eq!(material(world, near).as_deref(), Some(paint));
    assert_eq!(material(world, far).as_deref(), Some(""));
    assert_eq!(depth(world), before + 1);
    assert!(undo_world(world));
    assert_eq!(material(world, near).as_deref(), Some(""));

    // Alt: every mesh of the object, one undo step.
    let before = depth(world);
    let toast = release_drop(world, &root, paint, egui::Modifiers::ALT).expect("toast");
    assert!(toast.contains("(2)"), "{toast}");
    assert_eq!(material(world, near).as_deref(), Some(paint));
    assert_eq!(material(world, far).as_deref(), Some(paint));
    assert_eq!(depth(world), before + 1);
    assert!(undo_world(world));
    assert_eq!(material(world, near).as_deref(), Some(""));
    assert_eq!(material(world, far).as_deref(), Some(""));

    // Alt with nothing under the cursor changes nothing.
    world.insert_resource(aim_at(1000.0, 1000.0));
    let before = depth(world);
    let toast = release_drop(world, &root, paint, egui::Modifiers::ALT).expect("toast");
    assert!(toast.contains("No mesh"), "{toast}");
    assert_eq!(depth(world), before);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn giz_15_texture_drop_offers_material() {
    let root = project("giz15-texture");
    let mesh = write_mesh(&root, "wall");
    std::fs::write(root.join("assets/props/bricks.png"), b"png").expect("png");
    let texture = "assets/props/bricks.png";
    let mut app = app(&root);
    let world = app.world_mut();
    let wall = place_asset(world, &root, &mesh, Vec3::ZERO, None).expect("wall");
    settle(world);
    world.insert_resource(aim_at(1.0, 1.0));
    let before = depth(world);

    let toast = release_drop(world, &root, texture, egui::Modifiers::NONE).expect("a texture drop answers");
    assert!(toast.contains("Make a material"), "{toast}");
    let offer = world.resource::<TextureMaterialOffer>().clone();
    assert_eq!(offer.texture, texture);
    assert_eq!(offer.target, Some(wall.to_bits()));
    assert_eq!(offer.at, [40.0, 30.0]);
    assert_eq!(depth(world), before, "the offer itself writes nothing");
    assert!(!root.join("assets/props/bricks.material.ron").exists());

    let made = make_material_from_texture(world, &root, texture, Some(wall), false).expect("made");
    assert_eq!(made.material, "assets/props/bricks.material.ron");
    assert_eq!(made.assigned, 1);
    assert_eq!(depth(world), before + 1, "the assignment is one undo step");
    let bytes = std::fs::read(root.join(&made.material)).expect("material file");
    let material = regia_asset::MaterialAssetRon::from_ron(&bytes).expect("parses");
    assert_eq!(
        material.base.base_color_map,
        Some(regia_asset::TextureSlot::Path("props/bricks.png".to_string()))
    );
    assert_eq!(
        world.get::<MeshSource>(wall).map(|m| m.material.clone()),
        Some(made.material.clone())
    );
    // A second material from the same texture takes a free name.
    let again = make_material_from_texture(world, &root, texture, None, false).expect("again");
    assert_eq!(again.material, "assets/props/bricks_1.material.ron");
    assert_eq!(again.assigned, 0);
    assert!(undo_world(world));
    assert_eq!(
        world.get::<MeshSource>(wall).map(|m| m.material.clone()),
        Some(String::new())
    );

    // The agent drop with make_material accepts the offer in the same call.
    let out = call(
        world,
        "editor.drop_asset",
        json!({ "path": texture, "view": "front", "make_material": true }),
    )
    .expect("drop");
    assert_eq!(out["material"], json!("assets/props/bricks_2.material.ron"));
    assert!(world.get_resource::<TextureMaterialOffer>().is_none());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn giz_15_hint_line() {
    let none = DropChoice::default();
    let shift = DropChoice {
        under_selection: true,
        whole_object: false,
    };
    let alt = DropChoice {
        under_selection: false,
        whole_object: true,
    };
    let hint =
        |path: &str, choice, selected| drop_hint(path, kind_of_path(path), choice, selected).expect(path);
    assert!(hint("assets/a.gltf", none, true).contains("Shift"));
    assert!(hint("assets/a.gltf", shift, true).contains("under the selected"));
    assert!(hint("assets/a.prefab.ron", shift, false).contains("nothing is selected"));
    assert!(hint("assets/a.wav", none, false).contains("level root"));
    assert!(hint("assets/m.material.ron", none, false).contains("Alt"));
    assert!(hint("assets/m.material.ron", alt, false).contains("every mesh"));
    assert!(hint("assets/t.png", none, false).contains("make a material"));
    assert!(hint("assets/x.level.ron", none, false).contains("open"));
    assert_eq!(
        drop_hint("assets/notes.txt", ContentKind::Other, none, false),
        None
    );
    assert_eq!(
        DropChoice::from_modifiers(egui::Modifiers::SHIFT | egui::Modifiers::ALT),
        DropChoice {
            under_selection: true,
            whole_object: true
        }
    );

    // The hint is drawn at the bottom of the pane while a drag is over it, and follows the
    // held modifiers.
    let world = World::new();
    let drawn = |modifiers: egui::Modifiers| {
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events: vec![egui::Event::ModifiersChanged(modifiers)],
                    ..Default::default()
                },
                |ui| {
                    egui::DragAndDrop::set_payload(
                        ui.ctx(),
                        ContentDrag {
                            path: "assets/m.material.ron".to_string(),
                            kind: ContentKind::Other,
                        },
                    );
                    egui::CentralPanel::default().show(ui, |ui| {
                        hint_ui(ui, &world, ui.max_rect());
                    });
                },
            );
            out.textures_delta.clear();
            texts = out
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::epaint::Shape::Text(text) => Some(text.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>();
        }
        texts
    };
    assert!(
        drawn(egui::Modifiers::NONE)
            .iter()
            .any(|t| t.contains("this mesh"))
    );
    assert!(
        drawn(egui::Modifiers::ALT)
            .iter()
            .any(|t| t.contains("every mesh"))
    );

    let mut world = World::new();
    let out = hint_method(
        &mut world,
        &json!({ "path": "assets/a.gltf", "under_selection": true }),
    )
    .expect("hint");
    assert!(
        out["hint"]
            .as_str()
            .is_some_and(|h| h.contains("nothing is selected")),
        "{out}"
    );
}

#[test]
fn giz_15_modifiers_in_the_2d_pane() {
    // The 2D pane is the front orthographic pane: the agent drop aims through it.
    let root = project("giz15-2d");
    let mesh = write_mesh(&root, "tile");
    std::fs::write(root.join("assets/props/paint.material.ron"), b"material").expect("mat");
    let mut app = app(&root);
    let world = app.world_mut();
    let layer = plain(world, "Layer", Vec3::ZERO);
    world
        .get_resource_or_insert_with(Selection::default)
        .select_only(&[layer]);
    let before = depth(world);
    let out = call(
        world,
        "editor.drop_asset",
        json!({ "path": mesh, "view": "front", "under_selection": true }),
    )
    .expect("drop");
    assert!(
        out["toast"].as_str().is_some_and(|t| t.contains("under Layer")),
        "{out}"
    );
    assert!(
        out["hint"]
            .as_str()
            .is_some_and(|t| t.contains("under the selected")),
        "{out}"
    );
    assert_eq!(depth(world), before + 1);
    let tile = world
        .query::<(Entity, &MeshSource)>()
        .iter(world)
        .map(|(e, _)| e)
        .next()
        .expect("tile");
    assert_eq!(parent(world, tile), Some(layer));
    settle(world);

    // Alt through the front pane: the tile hit at the pane center gets the material on its
    // whole object (the layer's meshes).
    let out = call(
        world,
        "editor.drop_asset",
        json!({ "path": "assets/props/paint.material.ron", "view": "front", "whole_object": true }),
    )
    .expect("material");
    assert!(out["toast"].as_str().is_some_and(|t| t.contains("(1)")), "{out}");
    assert_eq!(
        world
            .get::<MeshSource>(tile)
            .map(|m| m.material.clone())
            .as_deref(),
        Some("assets/props/paint.material.ron")
    );
    assert!(undo_world(world));
    assert_eq!(
        world
            .get::<MeshSource>(tile)
            .map(|m| m.material.clone())
            .as_deref(),
        Some("")
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn broken_ref_tokens_match_whole_guids_only() {
    let guid = Guid(0x1234_5678_9abc_4def_8123_4567_89ab_cdef);
    let dashed = guid.to_string();
    assert!(holds_token(&format!("(target: \"{dashed}\")"), &dashed));
    assert!(!holds_token(&format!("(target: \"{dashed}0\")"), &dashed));
    let integer = guid.0.to_string();
    assert!(holds_token(&format!("(id: {integer})"), &integer));
    assert!(!holds_token(&format!("(id: 9{integer})"), &integer));
}

#[test]
fn place_menu_opens_and_escape_closes() {
    let root = project("giz06-menu");
    let mut app = app(&root);
    let world = app.world_mut();
    open_place_menu(world, egui::pos2(10.0, 10.0), aim_at(0.0, 0.0));
    let ctx = egui::Context::default();
    ctx.run_ui(egui::RawInput::default(), |ui| {
        assert_eq!(popups_ui(ui.ctx(), world), None);
    })
    .textures_delta
    .clear();
    assert!(world.get_resource::<PlaceMenu>().is_some(), "stays open");
    ctx.run_ui(
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ui| {
            let _ = popups_ui(ui.ctx(), world);
        },
    )
    .textures_delta
    .clear();
    assert!(world.get_resource::<PlaceMenu>().is_none(), "Escape closes it");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn place_menu_actions_are_registered() {
    for id in [
        "content.place_at_click",
        "content.replace_selected",
        "content.make_material",
        "content.make_material_cancel",
    ] {
        assert!(crate::agent_parity::find(id).is_some(), "{id}");
    }
    let names: Vec<&str> = methods().iter().map(|(schema, _)| schema.name).collect();
    assert_eq!(
        names,
        [
            "editor.place_asset",
            "editor.replace_with_asset",
            "editor.drop_asset",
            "editor.drop_hint"
        ]
    );
    // Toasts name entities by their Name.
    let mut world = World::new();
    let e = world.spawn(Name::new("Thing")).id();
    assert_eq!(entity_name(&world, e), "Thing");
}
