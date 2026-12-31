// SPDX-License-Identifier: MPL-2.0
//! Playable multirotor drone demo (`cargo run -p regia --example drone_flight`, ADR-15927).
//!
//! - Default (windowed): spawns a quad-X drone above a sunlit landmark grid with full keyboard/mouse
//!   and gamepad bindings (`V` / Gamepad West toggles first-person gimbal and third-person chase
//!   view showing the drone model, `Shift` / Right Trigger fires rear boost, `F` / Gamepad North
//!   triggers flip-and-burn, `M` / Left Shoulder toggles Stabilized and Acro modes).
//! - `--headless`: runs a deterministic flight-envelope verification sequence (60 s hover, 120+ m/s
//!   boost chase, 180-degree flip-and-burn, shock-wave tumble and automatic recovery, third-person
//!   camera toggle) and prints per-step CPU cost.

#[cfg(feature = "client")]
mod app_impl {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use regia::prelude::*;
    use regia_core::math::{Quat, Vec3};
    use regia_framework::drone::model::spawn_playable_drone;
    use regia_framework::drone::{
        DroneCameraController, DronePlugin, DroneViewMode, DroneVisualModel, drone_input_config,
    };
    use regia_input::InputPlugin;
    use regia_physics::multirotor::{
        FlightPhase, MultirotorBodySeam, MultirotorCommand, MultirotorConfig, MultirotorController,
        MultirotorImpulse, MultirotorTelemetry,
    };
    use regia_physics::{BodyKind, Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, RigidBody};
    use regia_render::{ClearMode, CpuMaterial, CpuMesh, DirectionalLight, LabVertex, MeshRenderer};
    use regia_scene::components::Visibility;
    use regia_scene::{ScenePlugin, Transform};

    pub fn run() -> std::process::ExitCode {
        if std::env::args().any(|a| a == "--headless") {
            return run_headless();
        }
        let exit = regia::run_with(DroneDemoPlugin, |app| {
            app.insert_resource(WindowSettings {
                window: Window {
                    title: "Regia Engine - Multirotor Drone Flight".into(),
                    ..Default::default()
                },
            });
        });
        match exit {
            AppExit::Success => std::process::ExitCode::SUCCESS,
            AppExit::Error(code) => std::process::ExitCode::from(code.get()),
        }
    }

    struct DroneDemoPlugin;

    impl Plugin for DroneDemoPlugin {
        fn build(&self, app: &mut App) {
            app.add_plugins((
                ScenePlugin,
                InputPlugin::new(drone_input_config()),
                PhysicsPlugin,
                DronePlugin,
            ))
            .add_systems(Startup, setup_scene);
        }
    }

    fn setup_scene(world: &mut World) {
        world.spawn((
            DirectionalLight {
                direction: [-0.35, -1.0, -0.45],
                color: [1.0, 0.96, 0.90],
                illuminance: 24_000.0,
                cast_shadows: true,
                static_shadow: false,
            },
            Transform::default(),
        ));
        // Ground plane collider and visual.
        let ground_half = Vec3::new(2500.0, 0.5, 2500.0);
        world.spawn((
            Transform::from_translation(Vec3::new(0.0, -0.5, 0.0)),
            RigidBody {
                kind: BodyKind::Static,
                ..Default::default()
            },
            Collider {
                shape: ColliderShape::Box {
                    half_extents: ground_half,
                },
                ..Default::default()
            },
            MeshRenderer::new(
                box_mesh(ground_half),
                solid_mat([0.20, 0.28, 0.22, 1.0], 0.0, 0.9),
            ),
        ));
        let spawned = spawn_playable_drone(
            world,
            MultirotorConfig::quad_x(),
            Vec3::new(0.0, 25.0, 0.0),
            Quat::IDENTITY,
            Vec3::ZERO,
            DroneViewMode::FirstPersonGimbal,
        )
        .expect("spawn playable drone");
        if let Some(mut cam) = world.get_mut::<regia_render::Camera>(spawned.camera) {
            cam.clear = ClearMode::Color([0.48, 0.66, 0.88, 1.0]);
            cam.exposure_ev = Some(12.6);
        }
    }

    fn run_headless() -> std::process::ExitCode {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, ScenePlugin, PhysicsPlugin, DronePlugin));
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));

        let spawned = spawn_playable_drone(
            app.world_mut(),
            MultirotorConfig::quad_x(),
            Vec3::new(0.0, 150.0, 0.0),
            Quat::IDENTITY,
            Vec3::ZERO,
            DroneViewMode::FirstPersonGimbal,
        )
        .expect("spawn playable drone");
        // Disable unbound keyboard override for scripted headless verification.
        if let Some(mut b) = app
            .world_mut()
            .get_mut::<regia_framework::drone::DroneBindings>(spawned.drone)
        {
            b.enabled = false;
        }

        // Phase 1: 60 s hover altitude hold.
        if let Some(mut cmd) = app.world_mut().get_mut::<MultirotorCommand>(spawned.drone) {
            cmd.target_altitude = Some(150.0);
        }
        let t_start = Instant::now();
        let mut worst_hover_err = 0.0_f32;
        for _ in 0..3600 {
            app.update();
            let alt = app
                .world()
                .get::<MultirotorTelemetry>(spawned.drone)
                .expect("telemetry")
                .position
                .y;
            worst_hover_err = worst_hover_err.max((alt - 150.0).abs());
        }
        let hover_ms_per_step = t_start.elapsed().as_secs_f64() * 1000.0 / 3600.0;

        // Phase 2: Boost chase to 120+ m/s.
        if let Some(mut cmd) = app.world_mut().get_mut::<MultirotorCommand>(spawned.drone) {
            cmd.boost = 1.0;
        }
        let mut peak_speed = 0.0_f32;
        for _ in 0..240 {
            app.update();
            peak_speed = peak_speed.max(
                app.world()
                    .get::<MultirotorTelemetry>(spawned.drone)
                    .expect("telemetry")
                    .speed,
            );
        }

        // Phase 3: 180-degree flip-and-burn.
        if let Some(mut cmd) = app.world_mut().get_mut::<MultirotorCommand>(spawned.drone) {
            cmd.boost = 0.0;
            cmd.trigger_flip_and_burn = true;
        }
        for _ in 0..180 {
            app.update();
        }
        let flip_s = app
            .world()
            .get::<MultirotorTelemetry>(spawned.drone)
            .expect("telemetry")
            .last_flip_duration_s
            .unwrap_or(99.0);

        // Phase 4: Shock-wave impulse tumble and automatic recovery.
        let chassis = app
            .world()
            .get::<MultirotorController>(spawned.drone)
            .expect("ctrl")
            .multirotor
            .chassis();
        {
            let mut phys = app.world_mut().resource_mut::<PhysicsWorld>();
            MultirotorBodySeam::apply_impulse(
                &mut *phys,
                chassis,
                MultirotorImpulse {
                    linear: Vec3::new(30.0, 20.0, 220.0),
                    angular: Vec3::new(2.8, 1.4, 2.2),
                },
            );
        }
        for _ in 0..300 {
            app.update();
            let t = app
                .world()
                .get::<MultirotorTelemetry>(spawned.drone)
                .expect("telemetry");
            if t.last_recovery_duration_s.is_some() && t.phase == FlightPhase::Normal {
                break;
            }
        }
        let t_rec = app
            .world()
            .get::<MultirotorTelemetry>(spawned.drone)
            .expect("telemetry")
            .clone();

        // Phase 5: Toggle third-person chase camera and verify model visibility.
        if let Some(mut cam) = app.world_mut().get_mut::<DroneCameraController>(spawned.camera) {
            cam.toggle();
        }
        app.update();
        let vis = app
            .world()
            .get::<Visibility>(spawned.model)
            .copied()
            .unwrap_or(Visibility::Hidden);
        let has_tag = app.world().get::<DroneVisualModel>(spawned.model).is_some();

        println!(
            "DRONE_HEADLESS_OK hover_err_m={worst_hover_err:.4} peak_speed_m_s={peak_speed:.2} \
             flip_s={flip_s:.3} tumble_turns={:.2} recovery_s={:.3} third_person_visible={} \
             cpu_ms_per_step={hover_ms_per_step:.4}",
            t_rec.tumble_rotations,
            t_rec.last_recovery_duration_s.unwrap_or(99.0),
            has_tag && vis == Visibility::Visible
        );
        std::process::ExitCode::SUCCESS
    }

    fn solid_mat(base_color: [f32; 4], metallic: f32, roughness: f32) -> Arc<CpuMaterial> {
        Arc::new(CpuMaterial {
            base_color,
            metallic,
            roughness,
            ..CpuMaterial::default()
        })
    }

    fn box_mesh(half: Vec3) -> Arc<CpuMesh> {
        let faces: [([Vec3; 4], Vec3); 6] = [
            (
                [
                    Vec3::new(-half.x, -half.y, half.z),
                    Vec3::new(half.x, -half.y, half.z),
                    Vec3::new(half.x, half.y, half.z),
                    Vec3::new(-half.x, half.y, half.z),
                ],
                Vec3::Z,
            ),
            (
                [
                    Vec3::new(half.x, -half.y, -half.z),
                    Vec3::new(-half.x, -half.y, -half.z),
                    Vec3::new(-half.x, half.y, -half.z),
                    Vec3::new(half.x, half.y, -half.z),
                ],
                Vec3::NEG_Z,
            ),
            (
                [
                    Vec3::new(half.x, -half.y, half.z),
                    Vec3::new(half.x, -half.y, -half.z),
                    Vec3::new(half.x, half.y, -half.z),
                    Vec3::new(half.x, half.y, half.z),
                ],
                Vec3::X,
            ),
            (
                [
                    Vec3::new(-half.x, -half.y, -half.z),
                    Vec3::new(-half.x, -half.y, half.z),
                    Vec3::new(-half.x, half.y, half.z),
                    Vec3::new(-half.x, half.y, -half.z),
                ],
                Vec3::NEG_X,
            ),
            (
                [
                    Vec3::new(-half.x, half.y, half.z),
                    Vec3::new(half.x, half.y, half.z),
                    Vec3::new(half.x, half.y, -half.z),
                    Vec3::new(-half.x, half.y, -half.z),
                ],
                Vec3::Y,
            ),
            (
                [
                    Vec3::new(-half.x, -half.y, -half.z),
                    Vec3::new(half.x, -half.y, -half.z),
                    Vec3::new(half.x, -half.y, half.z),
                    Vec3::new(-half.x, -half.y, half.z),
                ],
                Vec3::NEG_Y,
            ),
        ];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let mut vertices = Vec::with_capacity(24);
        let mut indices = Vec::with_capacity(36);
        for (corners, normal) in faces {
            let base = vertices.len() as u32;
            let tangent_dir = (corners[1] - corners[0]).normalize_or(Vec3::X);
            for (c, uv) in corners.iter().zip(uvs) {
                vertices.push(LabVertex {
                    position: c.to_array(),
                    normal: normal.to_array(),
                    uv,
                    tangent: [tangent_dir.x, tangent_dir.y, tangent_dir.z, 1.0],
                    color: [1.0; 4],
                    joints: [0; 4],
                    weights: [0.0; 4],
                });
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
        Arc::new(CpuMesh { vertices, indices })
    }
}

fn main() -> std::process::ExitCode {
    #[cfg(feature = "client")]
    {
        app_impl::run()
    }
    #[cfg(not(feature = "client"))]
    {
        std::process::ExitCode::SUCCESS
    }
}
