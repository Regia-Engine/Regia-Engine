// SPDX-License-Identifier: MPL-2.0
//! Tests for real per-part convex hulls, the controller motion driver, geometry inspection and
//! axis-spring hover controllers in [`regia_phys_core::seam`] (ADR-15574).

use std::sync::Arc;

use regia_phys_core::BodyType;
use regia_phys_core::arena::EntityId;
use regia_phys_core::body::{BodyDef, ShapeDef};
use regia_phys_core::collide::step::NoStatics;
use regia_phys_core::det_math::Mode;
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
use regia_phys_core::hash::StateHash;
use regia_phys_core::hover::{
    AxisHoverSeamDriver, HoverClass, HoverGround, HoverInput, HoverParams, HoverState,
};
use regia_phys_core::linalg::{Quaternion, Vec3};
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::seam::{
    Controller, ControllerDef, ControllerDriver, ControllerProposal, DefaultSeamHooks, EventKind, PairKind,
    Seam, SeamError, SeamParams, StandIn, collider_to_shape_with_model, hull_collider_shape,
    hull_shape_from_model,
};
use regia_phys_core::state::{restore, snapshot};
use regia_phys_core::types::ColliderShape;
use regia_phys_core::world::{BodyId, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn eid(index: u32) -> EntityId {
    EntityId { index, generation: 1 }
}

fn world_def(mode: Mode) -> WorldDef {
    WorldDef {
        mode,
        gravity: Vec3::ZERO,
        enable_sleep: false,
        ..WorldDef::default()
    }
}

fn box_points(center: [f32; 3], half: [f32; 3]) -> Vec<[f32; 3]> {
    let mut pts = Vec::with_capacity(8);
    for sx in [-1.0f32, 1.0] {
        for sy in [-1.0, 1.0] {
            for sz in [-1.0, 1.0] {
                pts.push([
                    center[0] + sx * half[0],
                    center[1] + sy * half[1],
                    center[2] + sz * half[2],
                ]);
            }
        }
    }
    pts
}

/// A 3-part L/T-shaped hover hull with wide open concave notches well inside its bounding sphere:
///
/// - `chassis`: `x in [-2, 2], y in [-0.5, 0.2], z in [-2, 2]`
/// - `turret`: `x in [-0.4, 0.4], y in [0.2, 2.2], z in [-0.5, 0.5]`
/// - `left_fin`: `x in [-2.0, -1.6], y in [0.2, 2.0], z in [-0.5, 0.5]`
///
/// The upper-right notch around `x = +1.3, y = +1.4, z = 0.0` lies well inside the bounding sphere
/// (radius > 2.9 m around `(0, 0.85, 0)`), yet completely outside all three convex parts.
fn notched_hover_model() -> CollisionModel {
    let hp = HullParams::default();
    let chassis = ConvexPart::from_points("chassis", &box_points([0.0, -0.15, 0.0], [2.0, 0.35, 2.0]), &hp)
        .expect("chassis");
    let turret = ConvexPart::from_points("turret", &box_points([0.0, 1.2, 0.0], [0.4, 1.0, 0.5]), &hp)
        .expect("turret");
    let left_fin = ConvexPart::from_points("left_fin", &box_points([-1.8, 1.1, 0.0], [0.2, 0.9, 0.5]), &hp)
        .expect("left_fin");
    CollisionModel::from_parts(vec![chassis, turret, left_fin]).expect("model")
}

fn single_wedge_model() -> CollisionModel {
    let hp = HullParams::default();
    let pts = vec![
        [-1.0, -0.4, -1.5],
        [1.0, -0.4, -1.5],
        [-1.0, 0.4, -1.5],
        [1.0, 0.4, -1.5],
        [-0.5, -0.4, 1.5],
        [0.5, -0.4, 1.5],
        [-0.3, 0.2, 1.5],
        [0.3, 0.2, 1.5],
    ];
    let hull = ConvexPart::from_points("wedge", &pts, &hp).expect("wedge");
    CollisionModel::from_parts(vec![hull]).expect("single model")
}

fn add_sphere_body(
    seam: &mut Seam,
    id: u32,
    body_type: BodyType,
    pos: Vec3,
    vel: Vec3,
    radius: f32,
    mass: f32,
) -> BodyId {
    let shape = ColliderShape::Sphere { radius };
    let mut def = BodyDef::new(body_type, pos, ShapeDef::new(Shape::sphere(Vec3::ZERO, radius)));
    def.linear_velocity = vel;
    def.enable_sleep = false;
    let body = seam.create_body(eid(id), &def, shape).expect("body");
    if body_type == BodyType::Dynamic && mass > 0.0 {
        let unit = Shape::sphere(Vec3::ZERO, radius).mass_data(1.0);
        seam.world_mut().set_mass_data(
            body,
            regia_phys_core::MassData {
                mass,
                center: unit.center,
                inertia: unit.inertia.scale(mass / unit.mass),
            },
        );
    }
    body
}

#[test]
fn collider_to_shape_with_model_maps_single_part_to_hull_and_multi_part_to_compound() {
    let single = single_wedge_model();
    let single_shape = hull_shape_from_model(&single);
    let mapped_single = collider_to_shape_with_model(single_shape, Some(&single)).expect("single hull");
    assert!(matches!(mapped_single, Shape::Hull(_)));

    let multi = notched_hover_model();
    let multi_shape = hull_collider_shape(&multi, 1.5);
    let mapped_multi = collider_to_shape_with_model(multi_shape, Some(&multi)).expect("compound hull");
    match mapped_multi {
        Shape::Compound(c) => assert_eq!(c.children().len(), 3),
        other => panic!("expected Compound for 3-part model, got {other:?}"),
    }

    // Without a model, ColliderShape::Hull retains the bounding-sphere fallback.
    let fallback = collider_to_shape_with_model(multi_shape, None).expect("fallback sphere");
    assert!(matches!(fallback, Shape::Sphere(_)));

    // Empty model is refused with BadHullModel.
    let empty = CollisionModel {
        parts: Vec::new(),
        centre: [0.0; 3],
        radius: 1.0,
        lo: [-1.0; 3],
        hi: [1.0; 3],
    };
    let err = collider_to_shape_with_model(multi_shape, Some(&empty)).expect_err("empty model");
    assert!(matches!(err, SeamError::BadHullModel(_)));
}

#[test]
fn push_pipeline_uses_real_per_part_hulls_not_bounding_sphere() {
    let model = Arc::new(notched_hover_model());
    let hull_shape = hull_shape_from_model(&model);
    let notch_start = Vec3::new(1.3, 1.4, 3.2);
    let turret_start = Vec3::new(0.0, 1.4, 3.2);

    // Sanity check: the notch point at z = 0 is strictly inside the model's bounding sphere.
    let centre = Vec3::new(model.centre[0], model.centre[1], model.centre[2]);
    let dist_notch = (Vec3::new(1.3, 1.4, 0.0) - centre).length();
    assert!(
        dist_notch + 0.25 < model.radius,
        "test geometry check: notch must be inside bounding sphere ({dist_notch} + 0.25 < {})",
        model.radius
    );

    // 1. With bounding-sphere fallback (no CollisionModel), a sphere flying through the notch hits!
    let mut sphere_seam = Seam::new(world_def(Mode::Strict), SeamParams::default());
    sphere_seam
        .add_controller(&ControllerDef {
            entity: eid(1),
            position: Vec3::ZERO,
            rotation: Quaternion::IDENTITY,
            velocity: Vec3::ZERO,
            shape: hull_shape,
            mass: 2000.0,
            stand_in: StandIn::Kinematic,
        })
        .expect("sphere fallback controller");
    let _probe_sphere = add_sphere_body(
        &mut sphere_seam,
        10,
        BodyType::Dynamic,
        notch_start,
        Vec3::new(0.0, 0.0, -12.0),
        0.2,
        50.0,
    );
    let mut sphere_hits = 0usize;
    for _ in 0..40 {
        sphere_seam.step(DT, &NoStatics);
        sphere_hits += sphere_seam.events().len();
    }
    assert!(
        sphere_hits > 0,
        "bounding-sphere fallback should block the notch probe"
    );

    // 2. With the real multi-part CollisionModel, the EXACT same probe passes cleanly through the notch!
    let mut hull_seam = Seam::new(world_def(Mode::Strict), SeamParams::default());
    hull_seam
        .add_controller_with_hull(
            &ControllerDef {
                entity: eid(1),
                position: Vec3::ZERO,
                rotation: Quaternion::IDENTITY,
                velocity: Vec3::ZERO,
                shape: hull_shape,
                mass: 2000.0,
                stand_in: StandIn::Kinematic,
            },
            Some(Arc::clone(&model)),
        )
        .expect("multi-part hull controller");
    assert!(matches!(
        hull_seam.controller_shape(eid(1)),
        Some(Shape::Compound(_))
    ));
    let notch_probe = add_sphere_body(
        &mut hull_seam,
        10,
        BodyType::Dynamic,
        notch_start,
        Vec3::new(0.0, 0.0, -12.0),
        0.2,
        50.0,
    );
    let mut notch_hits = 0usize;
    for _ in 0..40 {
        hull_seam.step(DT, &NoStatics);
        notch_hits += hull_seam.events().len();
    }
    assert_eq!(
        notch_hits, 0,
        "real multi-part hull must let the probe pass through the open concave notch"
    );
    assert!(
        hull_seam.world().position(notch_probe).z < -2.0,
        "notch probe should travel all the way past the hull"
    );

    // 3. Aiming at the actual turret part DOES collide with a Push event and imparts reaction!
    let mut turret_seam = Seam::new(world_def(Mode::Strict), SeamParams::default());
    turret_seam
        .add_controller_with_hull(
            &ControllerDef {
                entity: eid(1),
                position: Vec3::ZERO,
                rotation: Quaternion::IDENTITY,
                velocity: Vec3::ZERO,
                shape: hull_shape,
                mass: 2000.0,
                stand_in: StandIn::Kinematic,
            },
            Some(model),
        )
        .expect("multi-part hull controller");
    let _turret_probe = add_sphere_body(
        &mut turret_seam,
        11,
        BodyType::Dynamic,
        turret_start,
        Vec3::new(0.0, 0.0, -12.0),
        0.2,
        50.0,
    );
    let mut turret_push_events = 0usize;
    for _ in 0..40 {
        turret_seam.step(DT, &NoStatics);
        turret_push_events += turret_seam
            .events()
            .iter()
            .filter(|e| e.kind == EventKind::Push)
            .count();
    }
    assert!(
        turret_push_events > 0,
        "probe aimed at turret convex part must generate Push contact"
    );
    let ctrl_vz = turret_seam
        .controller(eid(1))
        .expect("controller")
        .velocity_after_reaction()
        .z;
    assert!(
        ctrl_vz < -0.1,
        "controller must take negative Z reaction from turret hit, got {ctrl_vz}"
    );
}

#[test]
fn obstacle_pipeline_uses_real_per_part_hulls_not_bounding_sphere() {
    let model = Arc::new(notched_hover_model());
    let hull_shape = hull_shape_from_model(&model);

    // A heavy obstacle hanging at the notch coordinates (x=1.3, y=1.4, z=0.0): inside the bounding
    // sphere as the craft drives along +Z from z=-4 to z=+4, outside all three convex parts.
    let run_with = |attach_model: bool, obstacle_x: f32| -> (usize, Vec3) {
        let mut seam = Seam::new(world_def(Mode::Strict), SeamParams::default());
        seam.add_controller_with_hull(
            &ControllerDef {
                entity: eid(1),
                position: Vec3::new(0.0, 0.0, -4.0),
                rotation: Quaternion::IDENTITY,
                velocity: Vec3::new(0.0, 0.0, 12.0),
                shape: hull_shape,
                mass: 2000.0,
                stand_in: StandIn::Kinematic,
            },
            attach_model.then(|| Arc::clone(&model)),
        )
        .expect("controller");
        let obs = add_sphere_body(
            &mut seam,
            20,
            BodyType::Dynamic,
            Vec3::new(obstacle_x, 1.4, 0.0),
            Vec3::ZERO,
            0.25,
            20_000.0,
        );
        let mut obs_events = 0usize;
        for _ in 0..50 {
            seam.step(DT, &NoStatics);
            assert_eq!(seam.pair_kind(eid(1), eid(20)), Some(PairKind::Obstacle));
            obs_events += seam
                .events()
                .iter()
                .filter(|e| e.kind == EventKind::Obstacle)
                .count();
        }
        (obs_events, seam.world().linear_velocity(obs))
    };

    let (sphere_events, _) = run_with(false, 1.3);
    assert!(
        sphere_events > 0,
        "bounding-sphere fallback should collide with the notch obstacle"
    );

    let (notch_events, notch_vel) = run_with(true, 1.3);
    assert_eq!(
        notch_events, 0,
        "real multi-part hull must pass cleanly beneath/beside the notch obstacle"
    );
    assert_eq!(notch_vel, Vec3::ZERO);

    let (turret_events, turret_vel) = run_with(true, 0.0);
    assert!(
        turret_events > 0,
        "turret convex part must collide with the centered obstacle"
    );
    assert!(
        turret_vel.z > 0.1,
        "heavy obstacle must receive opposite reaction impulse from turret hit, got {turret_vel:?}"
    );
}

#[test]
fn multi_part_hull_seam_snapshot_restore_and_driver_work_deterministically() {
    struct CruiseDriver {
        accel_z: f32,
        after_calls: usize,
    }
    impl ControllerDriver for CruiseDriver {
        fn drive_controller(
            &mut self,
            controller: &Controller,
            _reaction_dv: Vec3,
            dt: f32,
        ) -> Option<ControllerProposal> {
            let velocity = controller.velocity() + Vec3::new(0.0, 0.0, self.accel_z * dt);
            Some(ControllerProposal {
                position: controller.position() + velocity.scale(dt),
                rotation: controller.rotation(),
                velocity,
            })
        }
        fn after_controller_contacts(
            &mut self,
            _controller: &Controller,
            _resolved_position: Vec3,
            _resolved_velocity: Vec3,
        ) {
            self.after_calls += 1;
        }
    }

    let make = |mode: Mode| {
        let model = Arc::new(notched_hover_model());
        let shape = hull_shape_from_model(&model);
        let mut seam = Seam::new(world_def(mode), SeamParams::default());
        seam.add_controller_with_hull(
            &ControllerDef {
                entity: eid(1),
                position: Vec3::new(0.0, 0.0, -5.0),
                rotation: Quaternion::IDENTITY,
                velocity: Vec3::new(0.0, 0.0, 4.0),
                shape,
                mass: 2000.0,
                stand_in: StandIn::Kinematic,
            },
            Some(Arc::clone(&model)),
        )
        .expect("hull 1");
        let _crate_body = add_sphere_body(
            &mut seam,
            10,
            BodyType::Dynamic,
            Vec3::new(0.0, 1.2, 0.0),
            Vec3::ZERO,
            0.35,
            80.0,
        );
        let _heavy = add_sphere_body(
            &mut seam,
            20,
            BodyType::Dynamic,
            Vec3::new(0.0, 0.0, 5.0),
            Vec3::ZERO,
            0.6,
            15_000.0,
        );
        seam
    };

    let mut strict = make(Mode::Strict);
    let mut fast = make(Mode::Fast);
    let mut drv_s = CruiseDriver {
        accel_z: 3.0,
        after_calls: 0,
    };
    let mut drv_f = CruiseDriver {
        accel_z: 3.0,
        after_calls: 0,
    };

    for _ in 0..45 {
        strict.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut drv_s);
        fast.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut drv_f);
        assert_eq!(strict.state_hash(), fast.state_hash());
    }
    assert_eq!(drv_s.after_calls, 45);

    let bytes = snapshot(&strict, 45).expect("snapshot");
    let (tick, mut restored): (u64, Seam) = restore(&bytes).expect("restore");
    assert_eq!(tick, 45);
    assert_eq!(restored.state_hash(), strict.state_hash());
    assert!(
        restored.controller_hull(eid(1)).is_some(),
        "restored seam must keep attached CollisionModel"
    );
    assert!(matches!(
        restored.controller_shape(eid(1)),
        Some(Shape::Compound(_))
    ));

    let mut drv_r = CruiseDriver {
        accel_z: 3.0,
        after_calls: 0,
    };
    for _ in 0..45 {
        strict.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut drv_s);
        restored.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut drv_r);
        assert_eq!(strict.state_hash(), restored.state_hash());
        assert_eq!(strict.events(), restored.events());
    }
}

struct FlatHoverGround(f32);

impl FloorQuery for FlatHoverGround {
    fn floor_under(&self, _xz: [f32; 2], _y: f32) -> Option<FloorSample> {
        Some(FloorSample {
            y: self.0,
            normal: [0.0, 1.0, 0.0],
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
            rule: FloorRule::TerrainOnly,
        })
    }

    fn raw_ground(&self, xz: [f32; 2]) -> Option<FloorSample> {
        self.floor_under(xz, 0.0)
    }

    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }

    fn rest_floor(&self, xz: [f32; 2], y: f32, _c: f32) -> Option<FloorSample> {
        self.floor_under(xz, y)
    }

    fn ceiling_over(&self, _xz: [f32; 2], _y: f32) -> Option<f32> {
        None
    }

    fn layer_of_point(&self, _p: [f32; 3]) -> u32 {
        0
    }
}

impl HoverGround for FlatHoverGround {}

#[test]
fn axis_spring_hover_drives_seam_controller_against_crates_and_obstacles() {
    let model = Arc::new(single_wedge_model());
    let shape = hull_shape_from_model(&model);
    let mut seam = Seam::new(world_def(Mode::Strict), SeamParams::default());

    let mut hover_state = HoverState::new(HoverClass {
        altitude: 1.0,
        veloc_forward: 18.0,
        accel_thrust: 24.0,
        ..HoverClass::default()
    });
    hover_state.pose.position = Vec3::new(0.0, 1.0, 0.0);

    seam.add_controller_with_hull(
        &ControllerDef {
            entity: eid(1),
            position: hover_state.pose.position,
            rotation: Quaternion::IDENTITY,
            velocity: Vec3::ZERO,
            shape,
            mass: 1500.0,
            stand_in: StandIn::Kinematic,
        },
        Some(model),
    )
    .expect("hover controller");

    // Offset the light crate and heavy obstacle laterally so the light crate is not sandwiched
    // between the hover wedge and the heavy obstacle.
    let crate_body = add_sphere_body(
        &mut seam,
        10,
        BodyType::Dynamic,
        Vec3::new(0.7, 1.0, 4.0),
        Vec3::ZERO,
        0.4,
        60.0,
    );
    let wall_body = add_sphere_body(
        &mut seam,
        20,
        BodyType::Dynamic,
        Vec3::new(-0.5, 1.0, 8.5),
        Vec3::ZERO,
        1.0,
        20_000.0,
    );

    let params = HoverParams {
        tick_hz: 60.0,
        ..HoverParams::default()
    };
    let input = HoverInput {
        throttle: 1.0,
        manual: true,
        ..HoverInput::default()
    };
    let ground = FlatHoverGround(0.0);

    let mut states = [(eid(1), hover_state)];
    let inputs = [(eid(1), input)];
    let mut push_seen = 0usize;
    let mut obs_seen = 0usize;
    for _ in 0..90 {
        let mut driver = AxisHoverSeamDriver::new(&mut states, &inputs, &ground, &params);
        seam.step_with_driver(DT, &NoStatics, &mut DefaultSeamHooks, &mut driver);
        for e in seam.events() {
            match e.kind {
                EventKind::Push => push_seen += 1,
                EventKind::Obstacle => obs_seen += 1,
                EventKind::ControllerPair => {}
            }
        }
    }
    assert!(push_seen > 0, "axis-spring hover should push the light crate");
    assert!(
        obs_seen > 0,
        "axis-spring hover should collide with the heavy obstacle"
    );
    assert!(
        seam.world().position(crate_body).z > 4.5,
        "light crate should be pushed forward"
    );
    assert!(
        seam.world().linear_velocity(wall_body).z > 0.05,
        "heavy obstacle should take opposite impulse from axis-spring hover"
    );
}

#[test]
fn seam_geometry_inspection_hull_swap_and_removal_lifecycle() {
    let single = Arc::new(single_wedge_model());
    let multi = Arc::new(notched_hover_model());
    let mut seam = Seam::new(world_def(Mode::Strict), SeamParams::default());

    let mut def = ControllerDef {
        entity: eid(1),
        position: Vec3::ZERO,
        rotation: Quaternion::IDENTITY,
        velocity: Vec3::ZERO,
        shape: hull_shape_from_model(&single),
        mass: 1000.0,
        stand_in: StandIn::Driven {
            hertz: 10.0,
            damping_ratio: 1.0,
            max_force: 1.0e5,
        },
    };
    seam.add_controller_with_hull(&def, Some(Arc::clone(&single)))
        .expect("single");
    assert!(matches!(seam.controller_shape(eid(1)), Some(Shape::Hull(_))));

    seam.set_controller_hull(eid(1), Some(Arc::clone(&multi)))
        .expect("swap to multi");
    assert!(matches!(seam.controller_shape(eid(1)), Some(Shape::Compound(_))));
    assert_eq!(seam.controller_hull(eid(1)).map(|m| m.parts.len()), Some(3));

    let body = add_sphere_body(
        &mut seam,
        2,
        BodyType::Dynamic,
        Vec3::new(5.0, 0.0, 0.0),
        Vec3::ZERO,
        0.5,
        50.0,
    );
    assert!(seam.world().is_alive(body));
    assert_eq!(seam.geometries().count(), 2);
    assert!(seam.controller_geometry(eid(1)).is_some());
    assert!(seam.body_geometry(eid(2)).is_some());

    assert!(seam.remove_controller(eid(1)));
    assert!(!seam.remove_controller(eid(1)));
    assert!(seam.controller(eid(1)).is_none());
    assert_eq!(seam.geometries().count(), 1);

    assert!(seam.remove_body(eid(2)));
    assert!(!seam.remove_body(eid(2)));
    assert!(!seam.world().is_alive(body));
    assert_eq!(seam.geometries().count(), 0);

    // Re-adding the freed entity id succeeds cleanly.
    def.stand_in = StandIn::Kinematic;
    seam.add_controller_with_hull(&def, Some(single)).expect("re-add");
    assert_eq!(seam.controllers().len(), 1);
}
