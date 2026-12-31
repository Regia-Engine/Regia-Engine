// SPDX-License-Identifier: MPL-2.0
//! A load replaces the saved entities and nothing else (ADR-7601, spec 91 § 10.3 step 2).
//!
//! `World::despawn` takes an entity's whole `Children` subtree with it, so before ADR-7601 a load
//! destroyed every non-`Saveable` child of a `Saveable` entity (an emitter, a camera rig, a pooled
//! attachment) although the save never recorded it. Now such a child is detached before its
//! parent goes and re-parented to the respawned entity with the same stable id (`EntityGuid` and
//! level), keeping its local transform; without a match it stays at the root where it was.
//!
//! Every test saves the live world and loads the save back into the same world, the way a game's
//! quick-load does.

use regia_app::prelude::*;
use regia_core::id::Guid;
use regia_core::math::{Quat, Vec3};
use regia_ecs::ecs::hierarchy::ChildOf;
use regia_framework::save_game::{SaveGame, SavePlugin, SaveSlot, SaveSpec, Saveable};
use regia_scene::components::EntityGuid;
use regia_scene::level::LevelMember;
use regia_scene::propagate::propagate_transforms;
use regia_scene::transform::{GlobalTransform, Transform};
use regia_test_utils::unique_temp_dir;

/// A name to find an entity again after a load.
#[derive(Component, Reflect, Default, Clone, Debug, PartialEq)]
#[reflect(Component, Default)]
struct Tag(String);

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, SavePlugin::default()))
        .register_type::<Tag>()
        .register_type::<EntityGuid>()
        .register_type::<LevelMember>()
        .register_type::<Transform>()
        .register_type::<ChildOf>();
    app
}

fn tag(s: &str) -> Tag {
    Tag(s.to_string())
}

fn tagged(world: &mut World, tag: &str) -> Entity {
    let mut query = world.query::<(Entity, &Tag)>();
    let found: Vec<Entity> = query
        .iter(world)
        .filter(|(_, t)| t.0 == tag)
        .map(|(entity, _)| entity)
        .collect();
    assert_eq!(found.len(), 1, "exactly one entity tagged {tag:?}: {found:?}");
    found[0]
}

fn world_translation(world: &World, entity: Entity) -> Vec3 {
    world
        .get::<GlobalTransform>(entity)
        .map(GlobalTransform::translation)
        .expect("propagated")
}

fn parent_guid(world: &World, entity: Entity) -> Option<EntityGuid> {
    let parent = world.get::<ChildOf>(entity)?.parent();
    world.get::<EntityGuid>(parent).copied()
}

fn close(a: Vec3, b: Vec3) -> bool {
    (a - b).length() < 1e-4
}

/// Saves `app`'s world to a fresh slot, runs `between` on the world, then loads the save back.
fn save_then_load(app: &mut App, name: &str, between: impl FnOnce(&mut World)) {
    let dir = unique_temp_dir(&format!("save-unsaved-children-{name}"));
    let slot = SaveSlot {
        name: name.into(),
        path: dir.join(format!("{name}.save")),
        header: None,
    };
    SaveGame::save(&slot, app.world_mut(), &SaveSpec::default()).expect("save");
    between(app.world_mut());
    SaveGame::load(&slot, app.world_mut(), &SaveSpec::default()).expect("load");
    let _ = std::fs::remove_dir_all(&dir);
    propagate_transforms(app.world_mut());
}

const TORCH: EntityGuid = EntityGuid(Guid(0x7041_c400));

fn torch_with_emitter(world: &mut World) -> (Entity, Entity) {
    let torch = world
        .spawn((
            Saveable,
            tag("torch"),
            TORCH,
            Transform {
                translation: Vec3::new(10.0, 0.0, -4.0),
                rotation: Quat::from_rotation_y(0.5),
                ..Transform::IDENTITY
            },
        ))
        .id();
    let emitter = world
        .spawn((
            tag("emitter"),
            Transform::from_translation(Vec3::new(0.0, 1.5, 0.25)),
            ChildOf(torch),
        ))
        .id();
    propagate_transforms(world);
    (torch, emitter)
}

/// The acceptance case: a `Saveable` parent with a non-`Saveable` child survives save then load;
/// the child is alive, at the same world transform, under the parent with the same stable id.
#[test]
fn a_non_saveable_child_survives_a_load_under_its_respawned_parent() {
    let mut app = app();
    let (old_torch, emitter) = torch_with_emitter(app.world_mut());
    let before = world_translation(app.world(), emitter);

    save_then_load(&mut app, "acceptance", |_| {});

    let world = app.world_mut();
    assert!(
        world.get_entity(emitter).is_ok(),
        "the emitter is alive after the load"
    );
    let torch = tagged(world, "torch");
    assert_ne!(torch, old_torch, "the load respawned the saved torch");
    assert_eq!(world.get::<ChildOf>(emitter).map(ChildOf::parent), Some(torch));
    assert_eq!(parent_guid(world, emitter), Some(TORCH), "same parent id");
    let after = world_translation(world, emitter);
    assert!(close(before, after), "same world transform: {before} vs {after}");
    assert!(world.get_entity(old_torch).is_err(), "the old torch is gone");
}

/// A load moves the parent back to where the save found it; the attached child follows with its
/// local offset (it is part of the parent, not of the world).
#[test]
fn a_reattached_child_keeps_its_local_offset_when_the_parent_moves_back() {
    let mut app = app();
    let (torch, emitter) = torch_with_emitter(app.world_mut());
    let local = *app.world().get::<Transform>(emitter).expect("transform");
    let saved_world = world_translation(app.world(), emitter);

    save_then_load(&mut app, "moved", |world| {
        if let Some(mut t) = world.get_mut::<Transform>(torch) {
            t.translation = Vec3::new(-50.0, 3.0, 8.0);
        }
        propagate_transforms(world);
    });

    let world = app.world_mut();
    assert_eq!(parent_guid(world, emitter), Some(TORCH));
    assert_eq!(
        world.get::<Transform>(emitter).copied(),
        Some(local),
        "local offset kept"
    );
    let after = world_translation(world, emitter);
    assert!(
        close(saved_world, after),
        "back where the save had it: {saved_world} vs {after}"
    );
}

/// A runtime parent (no `EntityGuid`) now carries a stable `RuntimeSaveId` (ADR-16582): its
/// non-saveable child re-attaches to the respawned parent at its world pose, while a child of a
/// runtime parent absent from the save stays alive at the root where it was in the world.
#[test]
fn a_child_of_a_runtime_parent_reattaches_and_missing_parent_stays_at_root() {
    let mut app = app();
    let world = app.world_mut();
    let parent = world
        .spawn((
            Saveable,
            tag("pawn"),
            Transform::from_translation(Vec3::new(3.0, 0.0, 7.0)),
        ))
        .id();
    let rig = world
        .spawn((
            tag("camera rig"),
            Transform::from_translation(Vec3::new(0.0, 2.0, -5.0)),
            ChildOf(parent),
        ))
        .id();
    propagate_transforms(world);
    let before = world_translation(world, rig);

    let mut stray_rig = Entity::PLACEHOLDER;
    let mut stray_before = Vec3::ZERO;
    save_then_load(&mut app, "runtime", |world| {
        let late_parent = world
            .spawn((
                Saveable,
                tag("late_pawn"),
                Transform::from_translation(Vec3::new(-9.0, 1.0, 4.0)),
            ))
            .id();
        stray_rig = world
            .spawn((
                tag("stray rig"),
                Transform::from_translation(Vec3::new(0.0, 3.0, 0.0)),
                ChildOf(late_parent),
            ))
            .id();
        propagate_transforms(world);
        stray_before = world_translation(world, stray_rig);
    });

    let world = app.world_mut();
    let pawn = tagged(world, "pawn");
    assert!(world.get_entity(pawn).is_ok(), "the pawn was respawned");
    assert!(world.get_entity(rig).is_ok(), "the rig is alive after the load");
    assert_eq!(
        world.get::<ChildOf>(rig).map(ChildOf::parent),
        Some(pawn),
        "runtime parent carries a stable RuntimeSaveId: the rig re-attaches"
    );
    let after = world_translation(world, rig);
    assert!(close(before, after), "same world transform: {before} vs {after}");
    assert!(
        world.get_entity(stray_rig).is_ok(),
        "attachment of missing parent survives"
    );
    assert_eq!(
        world.get::<ChildOf>(stray_rig),
        None,
        "missing runtime parent: the stray rig stays a root"
    );
    let stray_after = world_translation(world, stray_rig);
    assert!(
        close(stray_before, stray_after),
        "stray rig keeps its world transform: {stray_before} vs {stray_after}"
    );
}

/// A saved hierarchy (a `Saveable` child under a `Saveable` parent) with a non-saveable grandchild:
/// the grandchild goes back under the respawned child, and the non-saveable child's own subtree
/// rides along untouched.
#[test]
fn nested_children_go_back_under_the_right_respawned_entity() {
    const ARM: EntityGuid = EntityGuid(Guid(0xa4));
    let mut app = app();
    let world = app.world_mut();
    let (torch, _) = torch_with_emitter(world);
    let arm = world
        .spawn((
            Saveable,
            tag("arm"),
            ARM,
            Transform::from_translation(Vec3::X),
            ChildOf(torch),
        ))
        .id();
    let light = world
        .spawn((tag("light"), Transform::from_translation(Vec3::Y), ChildOf(arm)))
        .id();
    let spark = world
        .spawn((tag("spark"), Transform::from_translation(Vec3::Z), ChildOf(light)))
        .id();
    propagate_transforms(world);
    let light_before = world_translation(world, light);
    let spark_before = world_translation(world, spark);

    save_then_load(&mut app, "nested", |_| {});

    let world = app.world_mut();
    let arm = tagged(world, "arm");
    assert_eq!(
        parent_guid(world, arm),
        Some(TORCH),
        "the saved hierarchy is rebuilt"
    );
    assert_eq!(world.get::<ChildOf>(light).map(ChildOf::parent), Some(arm));
    assert_eq!(world.get::<ChildOf>(spark).map(ChildOf::parent), Some(light));
    assert!(close(light_before, world_translation(world, light)));
    assert!(close(spark_before, world_translation(world, spark)));
    let emitter = tagged(world, "emitter");
    assert_eq!(parent_guid(world, emitter), Some(TORCH));
}

/// The stable id includes the level: a parent of another level with the same guid is not taken.
#[test]
fn the_parent_match_includes_the_level() {
    let level_a = LevelMember(0xaaaa);
    let level_b = LevelMember(0xbbbb);
    let mut app = app();
    let world = app.world_mut();
    let a = world
        .spawn((Saveable, tag("a"), TORCH, level_a, Transform::IDENTITY))
        .id();
    world.spawn((Saveable, tag("b"), TORCH, level_b, Transform::IDENTITY));
    let child = world
        .spawn((tag("child"), Transform::from_translation(Vec3::Y), ChildOf(a)))
        .id();
    propagate_transforms(world);

    save_then_load(&mut app, "level", |_| {});

    let world = app.world_mut();
    let a = tagged(world, "a");
    assert_eq!(world.get::<ChildOf>(child).map(ChildOf::parent), Some(a));
}

fn affine_close(a: GlobalTransform, b: GlobalTransform) -> bool {
    let diff = a.0.to_cols_array().into_iter().zip(b.0.to_cols_array());
    diff.into_iter().all(|(x, y)| (x - y).abs() < 1e-3)
}

/// KI-WD-051: a runtime-spawned `Saveable` parent (no `EntityGuid`) restores its stable id across
/// save/load so its non-`Saveable` attachment re-attaches with its local offset and exact world
/// transform (translation, rotation and scale).
#[test]
fn kib_saveable_parent_restore_runtime_parent_roundtrips_world_transform() {
    let mut app = app();
    let world = app.world_mut();
    let old_parent = world
        .spawn((
            Saveable,
            tag("runtime_parent"),
            Transform {
                translation: Vec3::new(10.0, 2.5, -4.0),
                rotation: Quat::from_rotation_y(0.7) * Quat::from_rotation_x(-0.25),
                scale: Vec3::new(1.5, 2.0, 0.75),
            },
        ))
        .id();
    let local_offset = Transform {
        translation: Vec3::new(0.5, 1.25, -2.0),
        rotation: Quat::from_rotation_z(0.4),
        scale: Vec3::new(0.8, 1.2, 1.0),
    };
    let rig = world
        .spawn((tag("camera_rig"), local_offset, ChildOf(old_parent)))
        .id();
    propagate_transforms(world);
    let saved_world = *world.get::<GlobalTransform>(rig).expect("propagated");

    save_then_load(&mut app, "kib-runtime-transform", |world| {
        if let Some(mut t) = world.get_mut::<Transform>(old_parent) {
            t.translation = Vec3::new(-40.0, 9.0, 12.0);
            t.rotation = Quat::from_rotation_y(-1.1);
            t.scale = Vec3::splat(3.0);
        }
        propagate_transforms(world);
    });

    let world = app.world_mut();
    assert!(world.get_entity(rig).is_ok(), "attachment survives load");
    let new_parent = tagged(world, "runtime_parent");
    assert_ne!(new_parent, old_parent, "parent was respawned");
    assert_eq!(
        world.get::<ChildOf>(rig).map(ChildOf::parent),
        Some(new_parent),
        "attachment re-attached to respawned runtime Saveable parent"
    );
    assert_eq!(
        world.get::<Transform>(rig).copied(),
        Some(local_offset),
        "local offset restored"
    );
    let after_world = *world.get::<GlobalTransform>(rig).expect("propagated");
    assert!(
        affine_close(saved_world, after_world),
        "world transform roundtrips: {saved_world:?} vs {after_world:?}"
    );
}

/// KI-WD-051: child-first spawn and save order (both `Saveable` child spawned before `Saveable`
/// parent and non-`Saveable` attachment spawned before its runtime `Saveable` parent) restores
/// the full hierarchy and world transforms.
#[test]
fn kib_saveable_parent_restore_child_first_spawn_and_save_order() {
    let dir = unique_temp_dir("kib-child-first");
    let slot = SaveSlot {
        name: "child_first".into(),
        path: dir.join("child_first.save"),
        header: None,
    };
    let mut app = app();
    let world = app.world_mut();

    // Spawn non-Saveable attachment and Saveable child BEFORE the Saveable parent so their
    // Entity indices (and save order) precede the parent.
    let early_attach = world
        .spawn((
            tag("early_attach"),
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
        ))
        .id();
    let saveable_child = world
        .spawn((
            Saveable,
            tag("saveable_child"),
            Transform {
                translation: Vec3::new(0.0, 2.0, 0.0),
                rotation: Quat::from_rotation_y(0.35),
                ..Transform::IDENTITY
            },
        ))
        .id();
    let saveable_parent = world
        .spawn((
            Saveable,
            tag("saveable_parent"),
            Transform {
                translation: Vec3::new(6.0, -1.0, 4.0),
                rotation: Quat::from_rotation_y(-0.5),
                ..Transform::IDENTITY
            },
        ))
        .id();
    world.entity_mut(saveable_child).insert(ChildOf(saveable_parent));
    world.entity_mut(early_attach).insert(ChildOf(saveable_parent));
    let child_attach = world
        .spawn((
            tag("child_attach"),
            Transform::from_translation(Vec3::new(0.0, 0.5, 1.0)),
            ChildOf(saveable_child),
        ))
        .id();
    let spark = world
        .spawn((
            tag("spark"),
            Transform::from_translation(Vec3::new(0.25, 0.25, 0.0)),
            ChildOf(child_attach),
        ))
        .id();
    propagate_transforms(world);
    let early_before = *world.get::<GlobalTransform>(early_attach).expect("propagated");
    let child_attach_before = *world.get::<GlobalTransform>(child_attach).expect("propagated");
    let spark_before = *world.get::<GlobalTransform>(spark).expect("propagated");

    SaveGame::save(&slot, app.world_mut(), &SaveSpec::default()).expect("save");
    let raw = SaveGame::load_raw(&slot, app.world_mut()).expect("raw");
    assert_eq!(raw.entities.len(), 2);
    // Child was spawned before parent, so save entry 0 carries `ChildOf` pointing to entry 1.
    assert!(
        raw.entities[0].components.contains_key("ChildOf"),
        "entry 0 is the child (child-first order): {:?}",
        raw.entities[0].components.keys().collect::<Vec<_>>()
    );
    assert!(
        !raw.entities[1].components.contains_key("ChildOf"),
        "entry 1 is the root parent"
    );

    // Move parent and child before loading.
    if let Some(mut t) = app.world_mut().get_mut::<Transform>(saveable_parent) {
        t.translation = Vec3::new(-99.0, 20.0, 50.0);
    }
    if let Some(mut t) = app.world_mut().get_mut::<Transform>(saveable_child) {
        t.translation = Vec3::new(0.0, 10.0, 0.0);
    }
    propagate_transforms(app.world_mut());

    SaveGame::load(&slot, app.world_mut(), &SaveSpec::default()).expect("load");
    propagate_transforms(app.world_mut());

    let world = app.world_mut();
    let new_parent = tagged(world, "saveable_parent");
    let new_child = tagged(world, "saveable_child");
    assert_eq!(
        world.get::<ChildOf>(new_child).map(ChildOf::parent),
        Some(new_parent)
    );
    assert_eq!(
        world.get::<ChildOf>(early_attach).map(ChildOf::parent),
        Some(new_parent)
    );
    assert_eq!(
        world.get::<ChildOf>(child_attach).map(ChildOf::parent),
        Some(new_child)
    );
    assert_eq!(
        world.get::<ChildOf>(spark).map(ChildOf::parent),
        Some(child_attach)
    );
    assert!(affine_close(
        early_before,
        *world.get::<GlobalTransform>(early_attach).expect("propagated")
    ));
    assert!(affine_close(
        child_attach_before,
        *world.get::<GlobalTransform>(child_attach).expect("propagated")
    ));
    assert!(affine_close(
        spark_before,
        *world.get::<GlobalTransform>(spark).expect("propagated")
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// KI-WD-051: missing runtime parents and despawned runtime ids are never confused with newly
/// spawned runtime parents (even across a fresh app reload), and attachments of missing parents
/// stay at root with their world transform intact.
#[test]
fn kib_saveable_parent_restore_missing_and_despawned_runtime_parents_never_misattach() {
    let dir = unique_temp_dir("kib-missing-despawned");
    let slot1 = SaveSlot {
        name: "slot1".into(),
        path: dir.join("slot1.save"),
        header: None,
    };
    let slot2 = SaveSlot {
        name: "slot2".into(),
        path: dir.join("slot2.save"),
        header: None,
    };
    let slot3 = SaveSlot {
        name: "slot3".into(),
        path: dir.join("slot3.save"),
        header: None,
    };

    // Session 1: spawn pawn_a and pawn_b, save slot1.
    let mut session1 = app();
    let pawn_a = session1
        .world_mut()
        .spawn((
            Saveable,
            tag("pawn_a"),
            Transform::from_translation(Vec3::new(2.0, 0.0, 0.0)),
        ))
        .id();
    let pawn_b = session1
        .world_mut()
        .spawn((
            Saveable,
            tag("pawn_b"),
            Transform::from_translation(Vec3::new(8.0, 0.0, 0.0)),
        ))
        .id();
    SaveGame::save(&slot1, session1.world_mut(), &SaveSpec::default()).expect("save slot1");

    // Despawn pawn_b, save slot2 (only pawn_a remains alive, but pawn_b's id was already spent).
    session1.world_mut().despawn(pawn_b);
    let _ = pawn_a;
    SaveGame::save(&slot2, session1.world_mut(), &SaveSpec::default()).expect("save slot2");

    // Session 2 (fresh app, simulating process restart): load slot2, then spawn pawn_c + rig_c
    // and attach rig_a to pawn_a. Save slot3, also spawn an unsaved pawn_u + rig_u.
    let mut session2 = app();
    SaveGame::load(&slot2, session2.world_mut(), &SaveSpec::default()).expect("load slot2");
    let pawn_a2 = tagged(session2.world_mut(), "pawn_a");
    let rig_a = session2
        .world_mut()
        .spawn((
            tag("rig_a"),
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            ChildOf(pawn_a2),
        ))
        .id();
    let pawn_c = session2
        .world_mut()
        .spawn((
            Saveable,
            tag("pawn_c"),
            Transform::from_translation(Vec3::new(20.0, 3.0, -5.0)),
        ))
        .id();
    let rig_c = session2
        .world_mut()
        .spawn((
            tag("rig_c"),
            Transform::from_translation(Vec3::new(1.0, 2.0, 0.0)),
            ChildOf(pawn_c),
        ))
        .id();
    SaveGame::save(&slot3, session2.world_mut(), &SaveSpec::default()).expect("save slot3");

    let pawn_u = session2
        .world_mut()
        .spawn((
            Saveable,
            tag("pawn_u"),
            Transform::from_translation(Vec3::new(-7.0, 4.0, 2.0)),
        ))
        .id();
    let rig_u = session2
        .world_mut()
        .spawn((
            tag("rig_u"),
            Transform::from_translation(Vec3::new(0.0, 0.5, 0.0)),
            ChildOf(pawn_u),
        ))
        .id();
    propagate_transforms(session2.world_mut());
    let rig_c_world = *session2
        .world()
        .get::<GlobalTransform>(rig_c)
        .expect("propagated");
    let rig_u_world = *session2
        .world()
        .get::<GlobalTransform>(rig_u)
        .expect("propagated");

    // Now load slot1 (which has pawn_a and pawn_b, NOT pawn_c or pawn_u).
    SaveGame::load(&slot1, session2.world_mut(), &SaveSpec::default()).expect("load slot1");
    propagate_transforms(session2.world_mut());

    let world = session2.world_mut();
    let pawn_a_reloaded = tagged(world, "pawn_a");
    let _pawn_b_reloaded = tagged(world, "pawn_b");
    assert_eq!(
        world.get::<ChildOf>(rig_a).map(ChildOf::parent),
        Some(pawn_a_reloaded),
        "rig_a re-attaches to pawn_a"
    );
    assert_eq!(
        world.get::<ChildOf>(rig_c),
        None,
        "rig_c must NOT collide with despawned pawn_b's id; it stays a root"
    );
    assert!(affine_close(
        rig_c_world,
        *world.get::<GlobalTransform>(rig_c).expect("propagated")
    ));
    assert_eq!(
        world.get::<ChildOf>(rig_u),
        None,
        "rig_u's unsaved parent is missing from slot1; it stays a root"
    );
    assert!(affine_close(
        rig_u_world,
        *world.get::<GlobalTransform>(rig_u).expect("propagated")
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// KI-WD-051: a save file whose `ChildOf` components form a cycle (self-loop or multi-node loop)
/// is refused with `SaveError::Corrupt` naming `save_entity_hierarchy_cycle` before the live world
/// is modified (atomic rollback).
#[test]
fn kib_saveable_parent_restore_cycle_in_save_refused_without_mutating_world() {
    use regia_ecs::reflect::ReflectMut;
    use regia_framework::save_game::SaveError;

    let dir = unique_temp_dir("kib-save-cycle");
    let mut source = app();
    let a = source.world_mut().spawn((Saveable, tag("a"))).id();
    let b = source.world_mut().spawn((Saveable, tag("b"), ChildOf(a))).id();
    let good_slot = SaveSlot {
        name: "good".into(),
        path: dir.join("good.save"),
        header: None,
    };
    SaveGame::save(&good_slot, source.world_mut(), &SaveSpec::default()).expect("save");
    let base_raw = SaveGame::load_raw(&good_slot, source.world_mut()).expect("raw");
    let _ = b;

    // 1. Self-cycle: entity 1 (`b`) points `ChildOf` to itself (marker 1).
    let mut self_raw = base_raw.clone();
    {
        let registry = source.world().resource::<AppTypeRegistry>().clone();
        let registry = registry.read();
        self_raw
            .map_component(&registry, "ChildOf", &mut |value| {
                if let ReflectMut::TupleStruct(s) = value.reflect_mut()
                    && let Some(e) = s.field_mut(0).and_then(|f| f.try_downcast_mut::<Entity>())
                {
                    *e = Entity::from_raw_u32(1).expect("marker 1");
                }
                Ok(())
            })
            .expect("rewrite self cycle");
    }
    let self_slot = SaveSlot {
        name: "self_cycle".into(),
        path: dir.join("self_cycle.save"),
        header: None,
    };
    SaveGame::save_raw(&self_slot, &self_raw).expect("write self cycle");

    // 2. Two-node cycle: entity 0 (`a`) gets `ChildOf(marker 1)` while entity 1 (`b`) has `ChildOf(marker 0)`.
    let mut pair_raw = base_raw.clone();
    let child_of_marker_1 = self_raw.entities[1]
        .components
        .get("ChildOf")
        .expect("ChildOf bytes")
        .clone();
    pair_raw.entities[0]
        .components
        .insert("ChildOf".into(), child_of_marker_1);
    let pair_slot = SaveSlot {
        name: "pair_cycle".into(),
        path: dir.join("pair_cycle.save"),
        header: None,
    };
    SaveGame::save_raw(&pair_slot, &pair_raw).expect("write pair cycle");

    // Live world with sentinel + attachment that must survive untouched when cyclic loads are refused.
    let mut target = app();
    let sentinel = target
        .world_mut()
        .spawn((
            Saveable,
            tag("sentinel"),
            Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)),
        ))
        .id();
    let attach = target
        .world_mut()
        .spawn((
            tag("sentinel_attach"),
            Transform::from_translation(Vec3::Y),
            ChildOf(sentinel),
        ))
        .id();

    for (label, cyclic_slot) in [("self", &self_slot), ("pair", &pair_slot)] {
        let err = match SaveGame::load(cyclic_slot, target.world_mut(), &SaveSpec::default()) {
            Err(err) => err,
            Ok(ok) => panic!("{label} cycle must be refused, got {ok:?}"),
        };
        assert!(
            matches!(err, SaveError::Corrupt(_)),
            "{label}: expected Corrupt, got {err:?}"
        );
        assert!(
            err.to_string().contains("save_entity_hierarchy_cycle"),
            "{label}: expected code in error: {err}"
        );
        assert!(
            target.world().get_entity(sentinel).is_ok(),
            "{label}: live sentinel must stay alive"
        );
        assert_eq!(
            target.world().get::<ChildOf>(attach).map(ChildOf::parent),
            Some(sentinel),
            "{label}: live attachment must stay parented to sentinel"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// KI-WD-051: when re-attaching a non-`Saveable` entity to its respawned runtime `Saveable` parent
/// would close a cycle (because the save records the `Saveable` entity as a child of that
/// non-`Saveable` entity), re-attachment is skipped, the non-`Saveable` entity stays a root at its
/// baked world pose, and `SaveEntityRefReport` records `save_entity_hierarchy_cycle`.
#[test]
fn kib_saveable_parent_restore_reattach_cycle_skipped_and_keeps_world_pose() {
    use regia_framework::save_entity_refs::SaveEntityRefReport;

    const MOUNT_GUID: EntityGuid = EntityGuid(Guid(0x5001));
    let mut app = app();
    let world = app.world_mut();
    let mount = world
        .spawn((
            tag("mount"),
            MOUNT_GUID,
            Transform::from_translation(Vec3::new(5.0, 0.0, 0.0)),
        ))
        .id();
    let turret = world
        .spawn((
            Saveable,
            tag("turret"),
            Transform::from_translation(Vec3::new(0.0, 2.0, 0.0)),
            ChildOf(mount),
        ))
        .id();
    propagate_transforms(world);

    let mut mount_world_before_load = GlobalTransform::IDENTITY;
    save_then_load(&mut app, "kib-reattach-cycle", |world| {
        // Invert the relationship after the save: turret is now root at (20, 0, 0) and mount is
        // parented under turret at local (1, 0, 0) -> world (21, 0, 0).
        world.entity_mut(turret).remove::<ChildOf>();
        if let Some(mut t) = world.get_mut::<Transform>(turret) {
            t.translation = Vec3::new(20.0, 0.0, 0.0);
        }
        if let Some(mut t) = world.get_mut::<Transform>(mount) {
            t.translation = Vec3::new(1.0, 0.0, 0.0);
        }
        world.entity_mut(mount).insert(ChildOf(turret));
        propagate_transforms(world);
        mount_world_before_load = *world.get::<GlobalTransform>(mount).expect("propagated");
    });

    let world = app.world_mut();
    let new_turret = tagged(world, "turret");
    assert_eq!(
        world.get::<ChildOf>(new_turret).map(ChildOf::parent),
        Some(mount),
        "saved turret restores under external mount"
    );
    assert_eq!(
        world.get::<ChildOf>(mount),
        None,
        "mount stays a root instead of closing a cycle with turret"
    );
    assert!(
        close(
            mount_world_before_load.translation(),
            world_translation(world, mount)
        ),
        "mount keeps its baked world pose: {:?} vs {:?}",
        mount_world_before_load.translation(),
        world_translation(world, mount)
    );
    let report = world.get_resource::<SaveEntityRefReport>().expect("load report");
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.code == "save_entity_hierarchy_cycle"),
        "expected cycle note in load report: {:?}",
        report.notes
    );
}

#[test]
fn duplicate_runtime_parent_ids_are_refused_before_detaching_children() {
    use regia_framework::save_game::SaveError;

    let dir = unique_temp_dir("duplicate-runtime-parent");
    let slot = SaveSlot {
        name: "duplicate".into(),
        path: dir.join("duplicate.save"),
        header: None,
    };
    let mut session = app();
    let world = session.world_mut();
    let parent = world.spawn((Saveable, tag("parent"))).id();
    world.spawn((Saveable, tag("other")));
    let child = world.spawn(ChildOf(parent)).id();
    SaveGame::save(&slot, world, &SaveSpec::default()).expect("save");
    let mut raw = SaveGame::load_raw(&slot, world).expect("read");
    raw.entity_ids[1] = raw.entity_ids[0];
    SaveGame::save_raw(&slot, &raw).expect("write duplicate");

    assert!(matches!(
        SaveGame::load(&slot, world, &SaveSpec::default()),
        Err(SaveError::Corrupt(message)) if message.contains("save_entity_ids_invalid")
    ));
    assert_eq!(world.get::<ChildOf>(child).map(ChildOf::parent), Some(parent));
    let _ = std::fs::remove_dir_all(dir);
}
