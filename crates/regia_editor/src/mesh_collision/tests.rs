// SPDX-License-Identifier: MPL-2.0
//! Collision from mesh: fits, preview, apply and undo (ADR-13310).

use super::*;
use crate::selection::Selection;
use regia_scene::prelude::GlobalTransform;

fn world() -> World {
    let mut world = World::new();
    world.insert_resource(UndoStack::new());
    world.insert_resource(Selection::default());
    world
}

fn spawn_mesh(world: &mut World, mesh: &str, at: Vec3) -> Entity {
    let transform = Transform::from_translation(at);
    world
        .spawn((
            MeshSource::new(mesh, ""),
            transform,
            GlobalTransform(transform.compute_affine()),
        ))
        .id()
}

fn call(world: &mut World, params: Value) -> Result<Value, RpcError> {
    editor_mesh_collision(world, &params)
}

fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn undo(world: &mut World) -> bool {
    world.resource_scope(|world, mut stack: Mut<UndoStack>| stack.undo(world))
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

/// The Box fit of the unit cube is its ±0.5 m bounds at the origin; a preview writes nothing.
#[test]
fn mesh_collision_box_fit_of_the_builtin_cube_is_half_a_meter_and_preview_writes_nothing() {
    let mut world = world();
    let cube = spawn_mesh(&mut world, MeshSource::BUILTIN_CUBE, Vec3::new(3.0, 0.0, 0.0));
    let out = call(
        &mut world,
        json!({"action": "preview", "fit": "box", "entities": [cube.to_bits()]}),
    )
    .expect("box preview");
    assert_eq!(out["preview"], true, "{out}");
    assert_eq!(out["fit"], "box", "{out}");
    let half = &out["entries"][0]["shape"]["half_extents"];
    for axis in 0..3 {
        let v = half[axis].as_f64().expect("half extent") as f32;
        assert!(close(v, 0.5), "{out}");
    }
    let offset = &out["entries"][0]["offset"];
    assert!(close(offset[0].as_f64().unwrap_or(9.0) as f32, 0.0), "{out}");
    assert!(
        world.get::<Collider>(cube).is_none(),
        "a preview writes no collider"
    );
    assert_eq!(
        world.resource::<UndoStack>().undo_depth(),
        0,
        "a preview is not an edit"
    );
    // The preview is drawn: 12 box edges in the cube's place.
    let segments = preview_segments(&world, [255, 255, 255, 255]);
    assert_eq!(segments.len(), 12);
    assert!(segments.iter().all(|s| s.a[0] > 2.0 && s.b[0] > 2.0));
    let out = call(&mut world, json!({"action": "cancel"})).expect("cancel");
    assert_eq!(out["preview"], false, "{out}");
    assert!(preview_segments(&world, [255; 4]).is_empty());
}

/// Apply writes one collider per target as a single undo step; an existing collider keeps its
/// settings; undo restores both the missing and the earlier collider.
#[test]
fn mesh_collision_apply_is_one_undo_step_and_undo_restores_the_colliders() {
    let mut world = world();
    let bare = spawn_mesh(&mut world, MeshSource::BUILTIN_SPHERE, Vec3::ZERO);
    let with = spawn_mesh(&mut world, MeshSource::BUILTIN_CUBE, Vec3::X * 4.0);
    let earlier = Collider {
        shape: ColliderShape::Box {
            half_extents: Vec3::splat(2.0),
        },
        sensor: true,
        ..Collider::default()
    };
    world.entity_mut(with).insert(earlier.clone());
    world.resource_mut::<Selection>().select_only(&[bare, with]);

    let err = call(&mut world, json!({"action": "apply"})).expect_err("no preview yet");
    assert_eq!(reason(&err), "mesh_collision_no_preview");

    call(&mut world, json!({"action": "preview", "fit": "sphere"}))
        .expect("sphere preview over the selection");
    let out = call(&mut world, json!({"action": "apply"})).expect("apply");
    assert_eq!(out["applied"], 2, "{out}");
    assert_eq!(out["preview"], false, "apply drops the preview: {out}");
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 1, "one undo step");

    let Some(Collider {
        shape: ColliderShape::Sphere { radius },
        ..
    }) = world.get::<Collider>(bare).cloned()
    else {
        panic!("the bare sphere got a sphere collider");
    };
    assert!(close(radius, 0.5), "{radius}");
    let applied = world.get::<Collider>(with).cloned().expect("collider");
    assert!(matches!(applied.shape, ColliderShape::Sphere { .. }));
    assert!(applied.sensor, "an existing collider keeps its settings");

    assert!(undo(&mut world));
    assert!(
        world.get::<Collider>(bare).is_none(),
        "undo removes the new collider"
    );
    assert_eq!(
        world.get::<Collider>(with),
        Some(&earlier),
        "undo restores the earlier one"
    );
}

/// An `asset` target fits every placed instance of that mesh and nothing else.
#[test]
fn mesh_collision_asset_target_reaches_every_instance() {
    let mut world = world();
    let a = spawn_mesh(&mut world, MeshSource::BUILTIN_SPHERE, Vec3::ZERO);
    let other = spawn_mesh(&mut world, MeshSource::BUILTIN_CUBE, Vec3::Y);
    let b = spawn_mesh(&mut world, MeshSource::BUILTIN_SPHERE, Vec3::Z * 5.0);
    let out = call(
        &mut world,
        json!({"action": "apply", "fit": "capsule", "asset": MeshSource::BUILTIN_SPHERE}),
    )
    .expect("apply on the asset's instances");
    assert_eq!(out["applied"], 2, "{out}");
    assert!(world.get::<Collider>(a).is_some());
    assert!(world.get::<Collider>(b).is_some());
    assert!(world.get::<Collider>(other).is_none());
    let err = call(
        &mut world,
        json!({"action": "preview", "asset": "assets/none.glb"}),
    )
    .expect_err("no instance");
    assert_eq!(reason(&err), "mesh_collision_no_target");
}

/// The hull fit is one convex hull of the cube's corners; the convex split answers hulls in a
/// compound or a single hull.
#[test]
fn mesh_collision_hull_and_convex_split_fit_the_cube() {
    let mut world = world();
    let cube = spawn_mesh(&mut world, MeshSource::BUILTIN_CUBE, Vec3::ZERO);
    let out = call(
        &mut world,
        json!({"action": "preview", "fit": "hull", "entities": [cube.to_bits()]}),
    )
    .expect("hull");
    assert_eq!(out["entries"][0]["shape"]["kind"], "convex_hull", "{out}");
    assert_eq!(out["entries"][0]["shape"]["points"], 8, "{out}");
    let out = call(
        &mut world,
        json!({"action": "preview", "fit": "convex_split", "entities": [cube.to_bits()], "max_hulls": 4, "resolution": 16}),
    )
    .expect("convex split");
    assert!(
        out["entries"][0]["hulls"].as_u64().is_some_and(|n| n >= 1),
        "{out}"
    );
    assert_eq!(out["params"]["max_hulls"], 4, "{out}");
    let kind = out["entries"][0]["shape"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(kind == "convex_hull" || kind == "compound", "{out}");
}

/// A capsule fits along the longest axis and holds every vertex.
///
/// The input samples a capsule of radius 0.3 and total length 4: rings of radius 0.3 from
/// x = -1.7 to 1.7 and a pole at each end (x = ±2). The tightest fit puts the caps' centers at
/// ±1.7, so the half-height is 1.7, not the 2.0 of the bounds.
#[test]
fn mesh_collision_capsule_follows_the_long_axis_and_holds_every_vertex() {
    let mut geometry = MeshGeometry::default();
    for i in 0..=20 {
        let x = -1.7 + 0.17 * i as f32;
        for (y, z) in [(0.3, 0.0), (-0.3, 0.0), (0.0, 0.3), (0.0, -0.3)] {
            geometry.positions.push(Vec3::new(x, y, z));
        }
    }
    geometry.positions.push(Vec3::new(-2.0, 0.0, 0.0));
    geometry.positions.push(Vec3::new(2.0, 0.0, 0.0));
    let fitted =
        fit_geometry(CollisionFit::Capsule, &geometry, &DecompositionParams::default()).expect("capsule");
    let ColliderShape::Capsule {
        half_height,
        radius,
        axis,
    } = fitted.shape
    else {
        panic!("a capsule");
    };
    assert_eq!(axis, ShapeAxis::X);
    assert!(close(radius, 0.3), "{radius}");
    // Every vertex is within the capsule: distance to the axis segment ≤ radius.
    for p in &geometry.positions {
        let t = p.x.clamp(-half_height, half_height);
        let d = (*p - Vec3::new(t, 0.0, 0.0)).length();
        assert!(d <= radius + 1e-4, "{p:?} outside: {d} > {radius}");
    }
    assert!(
        (half_height - 1.7).abs() < 1e-3,
        "the caps take part of the length: {half_height}"
    );
}

/// Refusals name a stable reason and change nothing.
#[test]
fn mesh_collision_refusals_carry_stable_reasons() {
    let mut world = world();
    let empty = world.spawn((Transform::IDENTITY,)).id();
    let cube = spawn_mesh(&mut world, MeshSource::BUILTIN_CUBE, Vec3::ZERO);
    let err = call(&mut world, json!({"action": "preview"})).expect_err("nothing selected");
    assert_eq!(reason(&err), "mesh_collision_no_target");
    let err = call(
        &mut world,
        json!({"action": "preview", "entities": [cube.to_bits()], "fit": "blob"}),
    )
    .expect_err("unknown fit");
    assert_eq!(reason(&err), "mesh_collision_unknown_fit");
    let err = call(
        &mut world,
        json!({"action": "preview", "entities": [cube.to_bits(), empty.to_bits()]}),
    )
    .expect_err("no mesh");
    assert_eq!(reason(&err), "mesh_collision_no_mesh");
    let err = call(
        &mut world,
        json!({"action": "preview", "entities": [cube.to_bits()], "fit": "convex_split", "max_hulls": 0}),
    )
    .expect_err("bad bounds");
    assert_eq!(reason(&err), "mesh_collision_bad_params");
    let err = call(&mut world, json!({"action": "explode"})).expect_err("bad action");
    assert_eq!(reason(&err), "mesh_collision_bad_params");
    assert!(world.get::<Collider>(cube).is_none());
    assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    let state = call(&mut world, json!({})).expect("state");
    assert_eq!(state["preview"], false, "{state}");
}
