// SPDX-License-Identifier: MPL-2.0
//! The physics sidecar density field reaches buoyancy the same way through the asset path and
//! through the beach lab's loader (`book/agents/beach-contracts.md`, "Density to buoyancy").
//!
//! The expected draft is Archimedes' law for an upright slab: density over the water's density.

use std::path::{Path, PathBuf};
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_asset::{AssetServer, AssetServerSettings};
use regia_asset_pipeline::{CookOptions, cook_project, host_platform};
use regia_core::math::Vec3;
use regia_ecs::prelude::Entity;
use regia_framework::buoyancy::BuoyancyPlugin;
use regia_physics::{
    AuthoredCollision, AuthoredCollisionStatus, BodyHandle, Collider, ColliderShape, Mass, PhysicsPlugin,
    PhysicsPose, PhysicsSidecarStatus, PhysicsWorld, RigidBody,
};
use regia_scene::Transform;
use regia_terrain::beach_lab::import_physics_sidecar;
use regia_terrain::water_body::float::{FloaterState, SEA_WATER_DENSITY};
use regia_terrain::water_body::hull_water::HullFloater;
use regia_terrain::water_body::tincal_physics;
use regia_terrain::water_body::{WaterBody, WaterLook};

#[path = "../../regia_asset_pipeline/tests/support/collision_glb.rs"]
#[expect(
    dead_code,
    reason = "the fixture module also serves tests that need its octahedron"
)]
mod collision_glb;
use collision_glb::{Node, cuboid, glb};

/// Half extents of the slab (m): wide enough to float upright at either density.
const HALF: [f32; 3] = [1.0, 0.25, 1.0];
/// Volume of the slab (m³).
const VOLUME: f32 = 2.0;
/// Water level (m).
const LEVEL: f32 = 2.0;

fn sidecar(name: &str, fields: &str) -> String {
    format!(
        r#"{{"format":"tincal-physics/1","bodies":{{"{name}":{{{fields}"center_of_mass":[0,0,0],"motion":"dynamic","volume":{VOLUME},"hulls":[{{"node":"collision_box_{name}","volume":{VOLUME}}}]}}}}}}"#
    )
}

/// A project whose `assets/props/<name>.glb` files are the slab, each with its sidecar, cooked.
fn project(tag: &str, bodies: &[(&str, Option<String>)]) -> PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    let props = root.join("assets/props");
    std::fs::create_dir_all(&props).expect("dirs");
    let slab = || {
        let [x, y, z] = HALF;
        Some(cuboid([-x, -y, -z], [x, y, z]))
    };
    let bytes = glb(&[
        Node {
            name: "Slab",
            translation: [0.0; 3],
            mesh: slab(),
        },
        Node {
            name: "collision_box_slab",
            translation: [0.0; 3],
            mesh: slab(),
        },
    ]);
    for (name, _) in bodies {
        std::fs::write(props.join(format!("{name}.glb")), &bytes).expect("glb");
    }
    let report = cook_project(CookOptions::for_host(root.clone())).expect("cook");
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    // The sidecar is a loose file the runtime reads, not a cook input: the cook lists it as a file
    // it does not cook, which is not an error of the models.
    for (name, text) in bodies {
        if let Some(text) = text {
            std::fs::write(props.join(format!("{name}.physics.json")), text).expect("sidecar");
        }
    }
    root
}

fn app(root: Option<&Path>) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    if let Some(root) = root {
        app.insert_resource(
            AssetServer::open(AssetServerSettings {
                project_root: root.to_path_buf(),
                platform: host_platform().to_string(),
                content_dir: None,
            })
            .expect("asset server"),
        );
    }
    app.add_plugins((PhysicsPlugin, BuoyancyPlugin));
    app.world_mut().spawn(WaterBody::plane(
        [0.0, LEVEL, 0.0],
        [50.0, 50.0],
        WaterLook::lake(),
    ));
    app
}

fn spawn_asset(app: &mut App, name: &str, x: f32) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(x, LEVEL + 0.3, 0.0)),
            RigidBody::dynamic(),
            AuthoredCollision::new(format!("assets/props/{name}.glb")),
        ))
        .id()
}

fn mass(app: &App, entity: Entity) -> f32 {
    let handle = app.world().get::<BodyHandle>(entity).expect("handle");
    app.world()
        .resource::<PhysicsWorld>()
        .body_snapshot(*handle)
        .expect("body")
        .mass
}

fn height(app: &App, entity: Entity) -> f32 {
    app.world()
        .get::<PhysicsPose>(entity)
        .expect("pose")
        .translation
        .y
}

fn within(got: f32, want: f32, share: f32) -> bool {
    (got - want).abs() <= share * want
}

#[test]
fn asset_and_lab_bodies_settle_at_the_density_of_the_sidecar() {
    let densities = [("light", 400.0_f32), ("heavy", 900.0)];
    let texts = densities.map(|(name, density)| {
        (
            name,
            Some(sidecar(
                name,
                &format!(r#""density":{density},"mass":{},"#, density * VOLUME),
            )),
        )
    });
    let root = project("beach-density", &texts);

    let mut asset_app = app(Some(&root));
    let slabs = [
        spawn_asset(&mut asset_app, "light", -8.0),
        spawn_asset(&mut asset_app, "heavy", 8.0),
    ];

    // The lab's loader reads the same text; its floater is one equal-volume sphere per hull.
    let mut lab_app = app(None);
    let balls = [0, 1].map(|i| {
        let text = texts[i].1.as_deref().expect("text");
        let body = import_physics_sidecar(text).expect("lab import").remove(0);
        let mut floater = body.floater.clone();
        floater.linear_drag = 4000.0;
        floater.angular_drag = 500.0;
        let radius = floater.points[0].radius;
        let inertia = 0.4 * body.mass_kg * radius * radius;
        lab_app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(16.0 * i as f32 - 8.0, LEVEL + 0.3, 0.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Sphere { radius },
                    // The explicit mass is the whole mass: a collider's own density adds to it.
                    density: 0.0,
                    ..Collider::default()
                },
                Mass::Explicit {
                    mass: body.mass_kg,
                    center_of_mass: Vec3::ZERO,
                    principal_inertia: Vec3::splat(inertia),
                },
                floater,
            ))
            .id()
    });

    for _ in 0..1200 {
        asset_app.update();
        lab_app.update();
    }

    for (i, (name, density)) in densities.into_iter().enumerate() {
        let want = density / SEA_WATER_DENSITY;
        let kg = mass(&asset_app, slabs[i]);
        assert!(
            within(kg, density * VOLUME, 1.0e-3),
            "{name}: the asset path gives {kg} kg, the sidecar states {}",
            density * VOLUME
        );
        assert!(within(mass(&lab_app, balls[i]), kg, 1.0e-3), "{name}: lab mass");

        let draft = LEVEL - (height(&asset_app, slabs[i]) - HALF[1]);
        assert!(
            within(draft / (2.0 * HALF[1]), want, 0.03),
            "{name}: draft {draft} m of {} m, want the share {want}",
            2.0 * HALF[1]
        );
        let lab = lab_app
            .world()
            .get::<FloaterState>(balls[i])
            .expect("lab floater")
            .forces
            .submerged_fraction;
        assert!(within(lab, want, 0.03), "{name}: lab share {lab}, want {want}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Absent, zero, negative and not-a-number densities give the documented result in every reader,
/// and a model without a sidecar keeps the default density and gets no floater.
#[test]
fn unusable_densities_are_refused_by_every_reader() {
    // JSON has no NaN: a bare one is not JSON, and a quoted one is not a number.
    let bad = [
        ("absent", "", "physics_sidecar_density_missing"),
        ("null", r#""density":null,"#, "physics_sidecar_density_missing"),
        ("zero", r#""density":0,"#, "physics_sidecar_density_not_positive"),
        (
            "negative",
            r#""density":-400,"#,
            "physics_sidecar_density_not_positive",
        ),
        (
            "zero_with_mass",
            r#""density":0,"mass":800,"#,
            "physics_sidecar_density_not_positive",
        ),
        ("nan", r#""density":NaN,"#, "physics_sidecar_format"),
        (
            "nan_text",
            r#""density":"NaN","#,
            "physics_sidecar_density_not_a_number",
        ),
    ];
    let mut files: Vec<(&str, Option<String>)> = bad
        .iter()
        .map(|(name, fields, _)| (*name, Some(sidecar(name, fields))))
        .collect();
    files.push(("mass_only", Some(sidecar("mass_only", r#""mass":800,"#))));
    files.push(("density_only", Some(sidecar("density_only", r#""density":400,"#))));
    files.push(("plain", None));
    let root = project("beach-density-bad", &files);
    let mut app = app(Some(&root));
    let bodies: Vec<Entity> = files
        .iter()
        .enumerate()
        .map(|(i, (name, _))| spawn_asset(&mut app, name, 4.0 * i as f32 - 20.0))
        .collect();
    for _ in 0..4 {
        app.update();
    }

    for (i, (name, text)) in files.iter().enumerate() {
        let world = app.world();
        assert!(
            matches!(
                world.get::<AuthoredCollisionStatus>(bodies[i]),
                Some(AuthoredCollisionStatus::Attached { shapes: 1, .. })
            ),
            "{name}: the collider is attached either way"
        );
        let density = world.get::<Collider>(bodies[i]).expect("collider").density;
        let status = world.get::<PhysicsSidecarStatus>(bodies[i]);
        let floats = world.get::<HullFloater>(bodies[i]).is_some();
        if let Some((_, _, code)) = bad.get(i) {
            assert!(
                matches!(status, Some(PhysicsSidecarStatus::Failed { code: got, .. }) if got == code),
                "{name}: {status:?}, want {code}"
            );
            assert_eq!(density, Collider::default().density, "{name}");
            assert!(!floats, "{name}: a refused density adds no floater");
            let text = text.as_deref().expect("text");
            assert!(
                import_physics_sidecar(text).is_err(),
                "{name}: the lab refuses it"
            );
            assert!(
                tincal_physics::import_str(text).is_err(),
                "{name}: the importer refuses it"
            );
        } else if let Some(text) = text {
            assert_eq!(density, 400.0, "{name}");
            assert!(floats, "{name}");
            let lab = import_physics_sidecar(text).expect("lab").remove(0);
            assert_eq!((lab.density, lab.mass_kg), (400.0, 800.0), "{name}");
            let imported = tincal_physics::import_str(text).expect("importer");
            assert_eq!(imported.bodies[0].shape_density, 400.0, "{name}");
        } else {
            assert_eq!(status, None, "{name}: no file, no status");
            assert_eq!(density, Collider::default().density, "{name}");
            assert!(!floats, "{name}");
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}
