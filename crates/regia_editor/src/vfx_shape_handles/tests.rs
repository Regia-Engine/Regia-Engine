// SPDX-License-Identifier: MPL-2.0
//! Shape handle tests: the object-frame math for sphere, box and cone, the wireframe, which entity
//! shows the handles, and the agent drag (one undo step per drag).

use regia_core::math::Quat;
use regia_scene::GlobalTransform;
use regia_scene::prelude::Transform;
use regia_vfx::format::RangeDef;
use serde_json::json;

use super::*;
use crate::vfx_editor::undo;

const REL: &str = "vfx/shapes.vfx.ron";

/// The VFX editor's fixture: a cone (`fountain`), a sphere (`burst`) and a box (`smoke`).
const HAND: &str = r##"// editor fixture
(version: 7, name: "fixture", system: (budget: 8000),
 emitters: [
  (name: "fountain", spawn: (mode: Rate(60.0), lifetime: (min: 0.8, max: 1.2)),
   init: (shape: Cone(angle: 20.0, length: (min: 0.0, max: 0.1)),
          velocity: (mode: Radial(speed: (min: 3.0, max: 4.0))), size: (min: 0.1, max: 0.2),
          color: [(t: 0.0, color: "#ffcc88")]),
   update: (gravity: (0.0, -6.0, 0.0), drag: 0.5,
            size_over_life: [(t: 0.0, v: 1.0), (t: 1.0, v: 2.0)],
            color_over_life: [(t: 0.0, color: "#ffffff"), (t: 1.0, color: "#ff4000")]),
   render: (mode: Billboard, blend: Additive, sprite: SoftDisc)),
  (name: "burst", spawn: (mode: Burst(40), lifetime: (min: 0.5, max: 1.0)),
   init: (shape: Sphere(radius: (min: 0.0, max: 0.3)), velocity: (mode: Radial(speed: (min: 2.0, max: 5.0))),
          size: (min: 0.05, max: 0.1)),
   update: (gravity: (0.0, -9.8, 0.0), alpha_over_life: [(t: 0.0, v: 1.0), (t: 1.0, v: 0.0)], kill_below: Some(0.0)),
   render: (mode: Stretched, blend: Additive, sprite: Spark)),
  (name: "smoke", spawn: (mode: Rate(12.0), lifetime: (min: 2.0, max: 3.0)),
   init: (shape: Box(half_extents: (0.3, 0.1, 0.3)), velocity: (mode: Directional(dir: (0.0, 0.0, 1.0), spread: 10.0, speed: (min: 0.5, max: 1.0))),
          size: (min: 0.4, max: 0.6)),
   update: (curl: Some((0.5, 0.4, 1.0)), wind_response: 0.4),
   render: (mode: Billboard, blend: Alpha, sprite: Puff, softness: 0.5,
            flipbook: Some((cols: 4, rows: 4, frames: 16, mode: OverLife)))),
 ],
)
"##;

fn handler(name: &str) -> Handler {
    methods()
        .into_iter()
        .find(|(m, _)| m.name == name)
        .map(|(_, h)| h)
        .expect("registered")
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    handler(name)(world, &params)
}

fn reason(e: &RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// A turned, scaled, moved object.
fn object_transform() -> Transform {
    Transform {
        translation: Vec3::new(3.0, 0.5, -2.0),
        rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
        scale: Vec3::splat(2.0),
    }
}

/// A world with [`HAND`] open in the VFX editor and an object to draw it at.
fn world_with_open_effect() -> (World, Entity) {
    let root = regia_test_utils::unique_temp_dir("vfx-shape-handles");
    let file = root.join(REL);
    std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
    std::fs::write(&file, HAND).expect("write");
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject { root: Some(root) });
    world.insert_resource(UndoStack::new());
    crate::vfx_editor::open_effect(&mut world, REL).expect("open");
    let t = object_transform();
    let entity = world.spawn((t, GlobalTransform(t.compute_affine()))).id();
    (world, entity)
}

fn select_emitter(world: &mut World, emitter: usize) {
    world.resource_mut::<VfxEditorPanel>().ui.selected = emitter;
}

fn shape_of(world: &World, emitter: usize) -> ShapeDef {
    world
        .resource::<VfxEditorPanel>()
        .doc()
        .expect("open")
        .state
        .def
        .emitters[emitter]
        .init
        .shape
        .clone()
}

fn undo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

fn sphere(min: f32, max: f32) -> ShapeDef {
    ShapeDef::Sphere {
        radius: RangeDef { min, max },
        surface: false,
    }
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

#[test]
fn fx03_handle_names_round_trip() {
    for kind in ShapeHandleKind::ALL {
        assert_eq!(ShapeHandleKind::parse(kind.param()), Some(kind));
    }
    assert_eq!(ShapeHandleKind::parse("radius"), None);
}

#[test]
fn fx03_sphere_box_and_cone_handles_resize_in_the_object_frame() {
    let object = object_transform().compute_affine();
    let at = |local: Vec3| object.transform_point3(local);

    // Sphere: the handles sit on the radii; a drag reads the local axis.
    let s = sphere(0.1, 0.3);
    let grips = handles_for(&s, object);
    assert_eq!(
        grips.iter().map(|g| g.kind).collect::<Vec<_>>(),
        [ShapeHandleKind::RadiusMax, ShapeHandleKind::RadiusMin]
    );
    assert!((grips[0].handle.anchor() - at(Vec3::X * 0.3)).length() < 1e-4);
    assert!((grips[1].handle.anchor() - at(Vec3::Y * 0.1)).length() < 1e-4);
    let v = resized(
        &s,
        object,
        ShapeHandleKind::RadiusMax,
        at(Vec3::new(0.8, 0.2, -0.1)),
    );
    assert!(v.is_some_and(|v| near(v, 0.8)), "{v:?}");
    // The maximum stops at the minimum, the minimum at the maximum and at zero.
    let v = resized(&s, object, ShapeHandleKind::RadiusMax, at(Vec3::X * 0.05));
    assert!(v.is_some_and(|v| near(v, 0.1)), "{v:?}");
    let v = resized(&s, object, ShapeHandleKind::RadiusMin, at(Vec3::Y * 0.9));
    assert!(v.is_some_and(|v| near(v, 0.3)), "{v:?}");
    let v = resized(&s, object, ShapeHandleKind::RadiusMin, at(Vec3::Y * -0.5));
    assert!(v.is_some_and(|v| near(v, 0.0)), "{v:?}");
    // Not a sphere's handle; a point that is not finite.
    assert_eq!(resized(&s, object, ShapeHandleKind::HalfX, at(Vec3::X)), None);
    assert_eq!(
        resized(&s, object, ShapeHandleKind::RadiusMax, Vec3::splat(f32::NAN)),
        None
    );

    // Box: one handle per face, each on its own axis, never below zero.
    let b = ShapeDef::Box {
        half_extents: (0.3, 0.1, 0.2),
        surface: false,
    };
    let grips = handles_for(&b, object);
    assert_eq!(grips.len(), 3);
    assert!((grips[2].handle.anchor() - at(Vec3::Z * 0.2)).length() < 1e-4);
    let v = resized(&b, object, ShapeHandleKind::HalfY, at(Vec3::new(0.5, 0.25, 0.5)));
    assert!(v.is_some_and(|v| near(v, 0.25)), "{v:?}");
    let v = resized(&b, object, ShapeHandleKind::HalfZ, at(Vec3::Z * -1.0));
    assert!(v.is_some_and(|v| near(v, 0.0)), "{v:?}");

    // Cone: the lengths on +Z, the angle from +Z, under the validator's 89 degrees.
    let c = ShapeDef::Cone {
        angle: 20.0,
        length: RangeDef { min: 0.2, max: 1.0 },
    };
    let grips = handles_for(&c, object);
    assert_eq!(
        grips.iter().map(|g| g.kind).collect::<Vec<_>>(),
        [
            ShapeHandleKind::LengthMax,
            ShapeHandleKind::LengthMin,
            ShapeHandleKind::Angle
        ]
    );
    let rim = 20.0_f32.to_radians().tan();
    assert!((grips[2].handle.anchor() - at(Vec3::new(rim, 0.0, 1.0))).length() < 1e-4);
    let tan30 = 30.0_f32.to_radians().tan();
    let v = resized(
        &c,
        object,
        ShapeHandleKind::Angle,
        at(Vec3::new(0.0, tan30 * 2.0, 2.0)),
    );
    assert!(v.is_some_and(|v| near(v, 30.0)), "{v:?}");
    let v = resized(&c, object, ShapeHandleKind::Angle, at(Vec3::new(1.0, 0.0, -1.0)));
    assert!(v.is_some_and(|v| near(v, CONE_ANGLE_MAX)), "{v:?}");
    let v = resized(&c, object, ShapeHandleKind::LengthMax, at(Vec3::Z * 0.1));
    assert!(v.is_some_and(|v| near(v, 0.2)), "{v:?}");
    let v = resized(&c, object, ShapeHandleKind::LengthMin, at(Vec3::Z * 0.5));
    assert!(v.is_some_and(|v| near(v, 0.5)), "{v:?}");
    // A zero-length cone keeps a usable angle handle off the apex.
    let flat = ShapeDef::Cone {
        angle: 45.0,
        length: RangeDef { min: 0.0, max: 0.0 },
    };
    let angle = handles_for(&flat, object)[2].handle.anchor();
    assert!((angle - at(Vec3::new(MIN_CONE_REACH, 0.0, MIN_CONE_REACH))).length() < 1e-4);

    // Points and meshes have no handles.
    assert!(handles_for(&ShapeDef::Point, object).is_empty());
    assert!(
        handles_for(
            &ShapeDef::MeshSurface {
                mesh: "rock".to_owned()
            },
            object
        )
        .is_empty()
    );
}

/// A ring has the radius handles of a sphere and draws flat, across the object's forward axis.
#[test]
fn ring_handles_resize_both_radii_and_draw_flat_circles() {
    let object = object_transform().compute_affine();
    let at = |local: Vec3| object.transform_point3(local);
    let ring = |min: f32, max: f32| ShapeDef::Ring {
        radius: RangeDef { min, max },
    };
    let r = ring(0.2, 0.5);
    let grips = handles_for(&r, object);
    assert_eq!(
        grips.iter().map(|g| g.kind).collect::<Vec<_>>(),
        [ShapeHandleKind::RadiusMax, ShapeHandleKind::RadiusMin]
    );
    assert!((grips[0].handle.anchor() - at(Vec3::X * 0.5)).length() < 1e-4);
    let v = resized(&r, object, ShapeHandleKind::RadiusMax, at(Vec3::X * 0.9));
    assert!(v.is_some_and(|v| near(v, 0.9)), "{v:?}");
    let v = resized(&r, object, ShapeHandleKind::RadiusMin, at(Vec3::Y * 0.8));
    assert!(v.is_some_and(|v| near(v, 0.5)), "{v:?}");

    let lines = wire_segments(&r);
    assert_eq!(lines.len(), 2 * CIRCLE_SEGMENTS);
    assert!(lines.iter().all(|(a, b)| near(a.z, 0.0) && near(b.z, 0.0)));
    assert_eq!(wire_segments(&ring(0.0, 0.5)).len(), CIRCLE_SEGMENTS);
}

#[test]
fn fx03_wireframe_follows_the_shape() {
    let segments = |shape: &ShapeDef| wire_segments(shape).len();
    // Three great circles per nonzero radius.
    assert_eq!(segments(&sphere(0.0, 0.3)), 3 * CIRCLE_SEGMENTS);
    assert_eq!(segments(&sphere(0.1, 0.3)), 6 * CIRCLE_SEGMENTS);
    for (a, _) in wire_segments(&sphere(0.0, 0.3)) {
        assert!(near(a.length(), 0.3));
    }
    // Twelve box edges, each as long as the box along its axis.
    let b = ShapeDef::Box {
        half_extents: (0.3, 0.1, 0.2),
        surface: false,
    };
    let edges = wire_segments(&b);
    assert_eq!(edges.len(), 12);
    let mut lengths: Vec<f32> = edges.iter().map(|(a, b)| (*b - *a).length()).collect();
    lengths.sort_by(f32::total_cmp);
    for (i, want) in [0.2_f32, 0.4, 0.6].into_iter().enumerate() {
        assert!(
            lengths[i * 4..i * 4 + 4].iter().all(|l| near(*l, want)),
            "{lengths:?}"
        );
    }
    // A cone: two discs and four apex lines; one disc when the minimum length is zero.
    let cone = |min: f32| ShapeDef::Cone {
        angle: 30.0,
        length: RangeDef { min, max: 1.0 },
    };
    assert_eq!(segments(&cone(0.5)), 2 * CIRCLE_SEGMENTS + 4);
    assert_eq!(segments(&cone(0.0)), CIRCLE_SEGMENTS + 4);
    assert!(wire_segments(&ShapeDef::Point).is_empty());
}

#[test]
fn fx03_handles_show_only_with_the_switch_and_a_sized_shape() {
    let (mut world, entity) = world_with_open_effect();
    select_emitter(&mut world, 1);
    assert!(!handles_show(&world, entity), "the switch is off by default");
    world.resource_mut::<VfxEditorPanel>().ui.shape_handles_on = true;
    assert!(handles_show(&world, entity));
    // A drag ends when its emitter is no longer the selected one.
    assert!(begin_drag(&mut world, entity, ShapeHandleKind::RadiusMax));
    select_emitter(&mut world, 2);
    let object = world_affine(&world, entity);
    assert!(!update_drag(&mut world, object.transform_point3(Vec3::X * 0.9)));
    assert!(!end_drag(&mut world));
    // Not on an entity the DCC feed owns.
    world
        .entity_mut(entity)
        .insert(regia_scene::prelude::FeedOwned { key: "feed".into() });
    assert!(!handles_show(&world, entity));
}

#[test]
fn fx03_shape_handle_drag_resizes_the_sphere_in_one_undo_step() {
    let (mut world, entity) = world_with_open_effect();
    select_emitter(&mut world, 1);
    let bits = entity.to_bits();

    let e = call(&mut world, "editor.vfx_shape_handles", json!({ "entity": bits }))
        .expect_err("the switch is off");
    assert_eq!(reason(&e), "vfx_editor_shape_handles_not_shown");
    let r = call(
        &mut world,
        "editor.vfx_shape_handles",
        json!({ "entity": bits, "enabled": true }),
    )
    .expect("handles");
    assert_eq!(r["enabled"], true);
    assert_eq!(r["emitter"], "burst");
    assert_eq!(r["shape"], "sphere");
    let names: Vec<&str> = r["handles"]
        .as_array()
        .expect("handles")
        .iter()
        .filter_map(|h| h["name"].as_str())
        .collect();
    assert_eq!(names, ["radius_max", "radius_min"]);

    // A parameter edit right before the drag stays its own step: the drag seals the stack.
    edit_effect(
        &mut world,
        &VfxChange::SetParam(1, ModuleKind::Init, "radius_max".to_owned(), ParamValue::Num(0.4)),
    )
    .expect("edit");
    let depth = undo_depth(&world);
    let object = world_affine(&world, entity);
    let to = object.transform_point3(Vec3::new(0.8, 0.1, 0.0)).to_array();
    let r = call(
        &mut world,
        "editor.vfx_shape_handle_drag",
        json!({ "entity": bits, "handle": "radius_max", "to": to, "steps": 6 }),
    )
    .expect("drag");
    assert_eq!(r["changed"], true);
    assert_eq!(
        undo_depth(&world),
        depth + 1,
        "a drag of six frames is one undo step"
    );
    assert!(matches!(shape_of(&world, 1), ShapeDef::Sphere { radius, .. } if near(radius.max, 0.8)));

    // A second drag is a second step.
    let to = object.transform_point3(Vec3::Y * 0.2).to_array();
    call(
        &mut world,
        "editor.vfx_shape_handle_drag",
        json!({ "entity": bits, "handle": "radius_min", "to": to }),
    )
    .expect("drag");
    assert_eq!(undo_depth(&world), depth + 2);
    assert!(
        matches!(shape_of(&world, 1), ShapeDef::Sphere { radius, .. } if near(radius.min, 0.2) && near(radius.max, 0.8))
    );
    assert!(undo(&mut world));
    assert!(
        matches!(shape_of(&world, 1), ShapeDef::Sphere { radius, .. } if near(radius.min, 0.0) && near(radius.max, 0.8))
    );
    assert!(undo(&mut world));
    assert!(matches!(shape_of(&world, 1), ShapeDef::Sphere { radius, .. } if near(radius.max, 0.4)));

    // Another shape's handle, and an emitter whose handles a box draws.
    let e = call(
        &mut world,
        "editor.vfx_shape_handle_drag",
        json!({ "entity": bits, "handle": "half_x", "to": [0.0, 0.0, 0.0] }),
    )
    .expect_err("not a sphere handle");
    assert_eq!(reason(&e), "vfx_editor_shape_handle_unknown");
    // A wrong-typed optional `steps` is refused, not ignored, and leaves no undo step.
    let depth = undo_depth(&world);
    let e = call(
        &mut world,
        "editor.vfx_shape_handle_drag",
        json!({ "entity": bits, "handle": "radius_max", "to": to, "steps": "six" }),
    )
    .expect_err("steps must be an integer");
    assert_eq!(e.code, regia_agent::protocol::INVALID_PARAMS);
    assert_eq!(undo_depth(&world), depth);
    select_emitter(&mut world, 2);
    let to = object.transform_point3(Vec3::X * 0.5).to_array();
    call(
        &mut world,
        "editor.vfx_shape_handle_drag",
        json!({ "entity": bits, "handle": "half_x", "to": to }),
    )
    .expect("box drag");
    assert!(
        matches!(shape_of(&world, 2), ShapeDef::Box { half_extents, .. } if near(half_extents.0, 0.5) && near(half_extents.1, 0.1))
    );
    // Turning the switch off hides them again.
    let r = call(
        &mut world,
        "editor.vfx_shape_handles",
        json!({ "enabled": false }),
    )
    .expect("off");
    assert_eq!(r["enabled"], false);
    assert!(!handles_show(&world, entity));
}
