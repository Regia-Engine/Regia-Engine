// SPDX-License-Identifier: MPL-2.0
use std::time::Duration;

use regia_animation::hair_sim::MAX_HAIR_COLLIDERS;
use regia_asset::groom::GroomAsset;
use regia_core::math::Quat;
use regia_render::{CpuMaterial, CpuMesh};
use regia_scene::Transform;
use regia_scene::weather::SceneWindMode;

use super::*;

fn groom() -> Arc<StrandGroom> {
    let asset = GroomAsset::from_ron(include_str!("../../../../docs/formats/groom.example.groom.ron"))
        .expect("example groom");
    Arc::new(StrandGroom::from_asset(&asset).expect("strands"))
}

fn material(groom: &Arc<StrandGroom>) -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial {
        strands: Some(groom.clone()),
        ..CpuMaterial::default()
    })
}

fn renderer(material: &Arc<CpuMaterial>) -> MeshRenderer {
    let mesh = CpuMesh {
        vertices: vec![],
        indices: vec![],
    };
    MeshRenderer::new(Arc::new(mesh), material.clone())
}

fn app(frame_hz: f64) -> App {
    let mut app = App::new();
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.add_plugins(MinimalPlugins)
        .insert_resource(fixed)
        .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / frame_hz,
        )))
        .add_plugins(HairSimPlugin);
    app
}

/// Hair on a head tilted a quarter turn, so gravity pulls it off its rest shape.
fn tilted() -> Transform {
    Transform::from_rotation(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2))
}

fn run_to(app: &mut App, entity: Entity, steps: u64) {
    for _ in 0..steps * 8 {
        if steps_of(app, entity) >= steps {
            return;
        }
        app.update();
    }
    panic!("the hair never reached {steps} steps");
}

fn steps_of(app: &App, entity: Entity) -> u64 {
    state(app, entity).solver().map_or(0, HairGuideSim::steps)
}

fn state(app: &App, entity: Entity) -> &HairSimInstance {
    app.world().get(entity).expect("glue state")
}

fn drawn(app: &App, entity: Entity) -> Arc<StrandGroom> {
    let mesh = app.world().get::<MeshRenderer>(entity).expect("mesh");
    mesh.material.strands.clone().expect("groom")
}

fn deflection(app: &App, entity: Entity) -> f32 {
    state(app, entity)
        .solver()
        .map_or(0.0, HairGuideSim::max_deflection)
}

#[test]
fn a_simulated_entity_poses_its_own_groom_and_leaves_the_shared_one_alone() {
    let mut app = app(60.0);
    let shared = groom();
    let original = material(&shared);
    let entity = app
        .world_mut()
        .spawn((tilted(), renderer(&original), HairSim::default()))
        .id();
    let still = app.world_mut().spawn((tilted(), renderer(&original))).id();
    run_to(&mut app, entity, 20);
    assert!(deflection(&app, entity) > 0.005, "gravity bends the hair");
    let own = drawn(&app, entity);
    assert!(own.is_posed() && !Arc::ptr_eq(&own, &shared));
    assert!(!shared.is_posed());
    assert!(Arc::ptr_eq(&drawn(&app, still), &shared));
    run_to(&mut app, entity, 25);
    assert!(Arc::ptr_eq(&own, &drawn(&app, entity)), "one fork per groom");
}

#[test]
fn stopping_returns_the_authored_shape() {
    let mut app = app(60.0);
    let shared = groom();
    let entity = app
        .world_mut()
        .spawn((tilted(), renderer(&material(&shared)), HairSim::default()))
        .id();
    run_to(&mut app, entity, 5);
    let own = drawn(&app, entity);
    assert!(own.is_posed());

    app.world_mut().get_mut::<HairSim>(entity).expect("sim").enabled = false;
    app.update();
    assert!(!own.is_posed() && state(&app, entity).solver().is_none());

    app.world_mut().get_mut::<HairSim>(entity).expect("sim").enabled = true;
    run_to(&mut app, entity, 5);
    assert!(own.is_posed(), "starting again uses the same groom");

    app.world_mut().entity_mut(entity).remove::<HairSim>();
    app.update();
    assert!(!own.is_posed() && state(&app, entity).solver().is_none());

    app.world_mut().entity_mut(entity).insert(HairSim::default());
    run_to(&mut app, entity, 5);
    let mut mesh = app.world_mut().get_mut::<MeshRenderer>(entity).expect("mesh");
    Arc::make_mut(&mut mesh.material).strands = None;
    app.update();
    assert!(state(&app, entity).solver().is_none(), "detached");
}

#[test]
fn a_frame_rate_does_not_change_the_steps() {
    let positions = |frame_hz: f64| {
        let mut app = app(frame_hz);
        app.insert_resource(SceneWind::manual([3.0, 0.0]));
        let entity = app
            .world_mut()
            .spawn((tilted(), renderer(&material(&groom())), HairSim::default()))
            .id();
        run_to(&mut app, entity, 30);
        assert_eq!(steps_of(&app, entity), 30);
        state(&app, entity).solver().expect("solver").world_positions()
    };
    let bits = |points: Vec<Vec3>| -> Vec<[u32; 3]> {
        points.iter().map(|p| p.to_array().map(f32::to_bits)).collect()
    };
    assert_eq!(bits(positions(60.0)), bits(positions(144.0)));
}

#[test]
fn wind_comes_from_the_field_then_the_scene() {
    let mut app = app(60.0);
    let entity = app
        .world_mut()
        .spawn((
            Transform::default(),
            renderer(&material(&groom())),
            HairSim {
                wind_scale: 0.5,
                ..HairSim::default()
            },
        ))
        .id();
    run_to(&mut app, entity, 5);
    assert_eq!(state(&app, entity).wind(), Vec3::ZERO);
    let calm = deflection(&app, entity);

    app.insert_resource(SceneWind::manual([8.0, 0.0]));
    run_to(&mut app, entity, 40);
    let wind = state(&app, entity).wind();
    assert!((wind.length() - 4.0).abs() < 1e-3, "{wind}");
    assert!(deflection(&app, entity) > calm + 0.002, "the wind moves the hair");

    // The field answers for the scene wind once it exists, off included.
    app.insert_resource(WindField {
        off: true,
        ..WindField::default()
    });
    run_to(&mut app, entity, 42);
    assert_eq!(state(&app, entity).wind(), Vec3::ZERO);
    app.insert_resource(WindField {
        turbulence_override: Some(0.0),
        ..WindField::with_mean([6.0, 0.0])
    });
    run_to(&mut app, entity, 44);
    assert!(state(&app, entity).wind().x > 0.5, "the field's mean wind");

    app.world_mut().remove_resource::<WindField>();
    app.insert_resource(SceneWind {
        mode: SceneWindMode::Off,
        ..SceneWind::CALM
    });
    run_to(&mut app, entity, 46);
    assert_eq!(state(&app, entity).wind(), Vec3::ZERO);
}

#[test]
fn a_collider_follows_its_entity_and_ends_with_it() {
    let mut app = app(60.0);
    let shared = groom();
    let tip = shared.rest_guides()[shared.guide_offsets()[1] as usize - 1];
    let ball = app
        .world_mut()
        .spawn(Transform::from_translation(Vec3::new(50.0, 0.0, 0.0)))
        .id();
    let entity = app
        .world_mut()
        .spawn((
            Transform::default(),
            renderer(&material(&shared)),
            HairSim {
                colliders: vec![HairBodyCollider {
                    entity: Some(ball),
                    offset: Vec3::ZERO,
                    shape: ColliderShape::Sphere { radius: 0.03 },
                }],
                ..HairSim::default()
            },
        ))
        .id();
    run_to(&mut app, entity, 5);
    let far = deflection(&app, entity);
    let beside = tip + Vec3::new(0.01, 0.0, 0.0);
    *app.world_mut().get_mut::<Transform>(ball).expect("ball") = Transform::from_translation(beside);
    run_to(&mut app, entity, 15);
    let near = deflection(&app, entity);
    assert!(near > far + 0.005, "the ball pushes the tip: {far} -> {near}");
    app.world_mut().despawn(ball);
    run_to(&mut app, entity, 400);
    assert!(state(&app, entity).error().is_none());
    assert!(deflection(&app, entity) < near * 0.5, "the hair falls back");
}

#[test]
fn refused_settings_are_reported_and_the_last_good_ones_kept() {
    let mut app = app(60.0);
    let entity = app
        .world_mut()
        .spawn((tilted(), renderer(&material(&groom())), HairSim::default()))
        .id();
    run_to(&mut app, entity, 3);
    let mut sim = app.world_mut().get_mut::<HairSim>(entity).expect("sim");
    sim.params.damping = 2.0;
    app.update();
    assert_eq!(state(&app, entity).error(), Some(&HairSimError::Value("damping")));
    run_to(&mut app, entity, 6);
    let solver = state(&app, entity).solver().expect("still runs");
    assert_eq!(solver.params(), &HairSimParams::default());

    let mut sim = app.world_mut().get_mut::<HairSim>(entity).expect("sim");
    sim.params.damping = 0.2;
    let ball = HairBodyCollider {
        entity: None,
        offset: Vec3::ZERO,
        shape: ColliderShape::Sphere { radius: 0.01 },
    };
    sim.colliders = vec![ball; MAX_HAIR_COLLIDERS + 1];
    app.update();
    app.update();
    assert_eq!(
        state(&app, entity).error(),
        Some(&HairSimError::TooManyColliders(MAX_HAIR_COLLIDERS + 1))
    );
    app.world_mut()
        .get_mut::<HairSim>(entity)
        .expect("sim")
        .colliders
        .clear();
    app.update();
    app.update();
    assert_eq!(state(&app, entity).error(), None);
}

#[test]
fn hidden_hair_is_stepped_but_not_uploaded() {
    let mut app = app(60.0);
    let entity = app
        .world_mut()
        .spawn((
            tilted(),
            renderer(&material(&groom())),
            HairSim::default(),
            InheritedVisibility(false),
        ))
        .id();
    run_to(&mut app, entity, 5);
    assert!(!drawn(&app, entity).is_posed());
    app.world_mut()
        .entity_mut(entity)
        .insert(InheritedVisibility(true));
    app.update();
    assert!(drawn(&app, entity).is_posed());
}
