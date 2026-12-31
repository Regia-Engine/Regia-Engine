// SPDX-License-Identifier: MPL-2.0
//! Procedural multirotor 3D model and complete playable drone spawner (`client` feature, ADR-15927).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_physics::multirotor::{MultirotorConfig, MultirotorError, spawn_multirotor};
use regia_render::{Camera, CpuMaterial, CpuMesh, LabVertex, MeshRenderer};
use regia_scene::Transform;
use regia_scene::components::Visibility;

use super::{DroneBindings, DroneCameraController, DroneRotorVisual, DroneViewMode, DroneVisualModel};

/// Entities created by [`spawn_playable_drone`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedPlayableDrone {
    /// Root drone physics and flight-controller entity.
    pub drone: Entity,
    /// Active camera entity carrying [`Camera`] and [`DroneCameraController`].
    pub camera: Entity,
    /// Visual airframe root carrying [`DroneVisualModel`] and [`Visibility`].
    pub model: Entity,
    /// Visual spinning rotor blade entities carrying [`DroneRotorVisual`].
    pub rotors: Vec<Entity>,
}

/// Spawns a complete playable drone: dynamic multirotor body, [`DroneBindings`], procedural 3D
/// airframe + spinning rotor meshes under a [`DroneVisualModel`] child, and a camera with
/// [`DroneCameraController`] in `initial_view`.
///
/// # Errors
/// Returns [`MultirotorError`] if `PhysicsWorld` is missing or configuration/pose is invalid.
pub fn spawn_playable_drone(
    world: &mut World,
    config: MultirotorConfig,
    translation: Vec3,
    rotation: Quat,
    linear_velocity: Vec3,
    initial_view: DroneViewMode,
) -> Result<SpawnedPlayableDrone, MultirotorError> {
    let airframe_mesh = build_drone_airframe_mesh(&config);
    let rotor_mesh = build_rotor_blade_mesh(0.14);
    let rotor_positions: Vec<Vec3> = config.rotors.iter().map(|r| r.position).collect();

    let drone = spawn_multirotor(world, config, translation, rotation, linear_velocity)?;
    world.entity_mut(drone).insert(DroneBindings::default());

    let model_vis = match initial_view {
        DroneViewMode::FirstPersonGimbal => Visibility::Hidden,
        DroneViewMode::ThirdPersonChase => Visibility::Visible,
    };

    let model = world
        .spawn((
            Transform::default(),
            model_vis,
            ChildOf(drone),
            DroneVisualModel { drone },
            MeshRenderer::new(airframe_mesh, solid_material([0.16, 0.19, 0.23, 1.0], 0.45, 0.35)),
        ))
        .id();

    let rotor_mat = solid_material([0.85, 0.32, 0.14, 1.0], 0.15, 0.45);
    let mut rotors = Vec::with_capacity(rotor_positions.len());
    for (idx, pos) in rotor_positions.into_iter().enumerate() {
        let r = world
            .spawn((
                Transform::from_translation(pos + Vec3::new(0.0, 0.035, 0.0)),
                Visibility::Inherited,
                ChildOf(model),
                DroneRotorVisual {
                    drone,
                    rotor_index: idx,
                    angle_rad: 0.0,
                },
                MeshRenderer::new(Arc::clone(&rotor_mesh), Arc::clone(&rotor_mat)),
            ))
            .id();
        rotors.push(r);
    }

    let mut cam_ctrl = DroneCameraController::new(drone, initial_view);
    let (cam_pos, cam_rot) = match initial_view {
        DroneViewMode::FirstPersonGimbal => cam_ctrl.gimbal.step_pose(
            translation,
            rotation,
            regia_physics::multirotor::FlightPhase::Normal,
            0.0,
        ),
        DroneViewMode::ThirdPersonChase => {
            cam_ctrl
                .chase
                .step_pose(translation, rotation, linear_velocity, 0.0)
        }
    };
    let camera = world
        .spawn((
            Transform {
                translation: cam_pos,
                rotation: cam_rot,
                scale: Vec3::ONE,
            },
            Camera {
                fov_y: 65.0_f32.to_radians(),
                near: 0.08,
                far: 8000.0,
                ..Camera::default()
            },
            cam_ctrl,
        ))
        .id();

    Ok(SpawnedPlayableDrone {
        drone,
        camera,
        model,
        rotors,
    })
}

/// Builds a procedural 3D multirotor mesh (fuselage canopy, arms to every rotor hub, motor pods,
/// nose gimbal housing and rear boost nozzle) from `config`.
#[must_use]
pub fn build_drone_airframe_mesh(config: &MultirotorConfig) -> Arc<CpuMesh> {
    let mut boxes: Vec<(Vec3, Vec3, Quat)> = Vec::with_capacity(config.rotors.len() * 2 + 4);
    // Central fuselage pod.
    boxes.push((Vec3::ZERO, Vec3::new(0.14, 0.065, 0.24), Quat::IDENTITY));
    // Nose camera gimbal housing.
    boxes.push((
        Vec3::new(0.0, -0.06, -0.22),
        Vec3::new(0.055, 0.045, 0.055),
        Quat::IDENTITY,
    ));
    // Rear boost thruster shroud.
    boxes.push((
        config.boost.position,
        Vec3::new(0.075, 0.055, 0.11),
        Quat::IDENTITY,
    ));
    // Rotor arms + motor cans.
    for rotor in &config.rotors {
        let p = rotor.position;
        let mid = Vec3::new(p.x * 0.5, p.y * 0.5, p.z * 0.5);
        let horiz = Vec3::new(p.x, 0.0, p.z);
        let len = horiz.length().max(0.05);
        let yaw = -regia_core::math::det_atan2(horiz.x, -horiz.z);
        let arm_rot = regia_core::math::det_quat_from_axis_angle(Vec3::Y, yaw);
        boxes.push((mid, Vec3::new(0.025, 0.018, len * 0.5), arm_rot));
        boxes.push((p, Vec3::new(0.045, 0.030, 0.045), Quat::IDENTITY));
    }
    merged_oriented_boxes(&boxes)
}

/// Builds a two-blade rotor prop mesh centered at origin with blade tip radius `radius` meters.
#[must_use]
pub fn build_rotor_blade_mesh(radius: f32) -> Arc<CpuMesh> {
    let r = radius.clamp(0.04, 1.0);
    merged_oriented_boxes(&[
        (Vec3::ZERO, Vec3::new(r, 0.005, 0.016), Quat::IDENTITY),
        (Vec3::ZERO, Vec3::new(0.018, 0.010, 0.018), Quat::IDENTITY),
    ])
}

fn solid_material(base_color: [f32; 4], metallic: f32, roughness: f32) -> Arc<CpuMaterial> {
    Arc::new(CpuMaterial {
        base_color,
        metallic,
        roughness,
        ..CpuMaterial::default()
    })
}

fn merged_oriented_boxes(boxes: &[(Vec3, Vec3, Quat)]) -> Arc<CpuMesh> {
    let mut vertices = Vec::with_capacity(boxes.len() * 24);
    let mut indices = Vec::with_capacity(boxes.len() * 36);
    for &(center, half, rot) in boxes {
        push_oriented_box(&mut vertices, &mut indices, center, half, rot);
    }
    Arc::new(CpuMesh { vertices, indices })
}

fn push_oriented_box(
    vertices: &mut Vec<LabVertex>,
    indices: &mut Vec<u32>,
    center: Vec3,
    half: Vec3,
    rot: Quat,
) {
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
    for (corners, normal) in faces {
        let base = vertices.len() as u32;
        let world_n = (rot * normal).normalize_or(Vec3::Y);
        let tangent_dir = (rot * (corners[1] - corners[0])).normalize_or(Vec3::X);
        for (corner, uv) in corners.iter().zip(uvs) {
            let p = center + rot * *corner;
            vertices.push(LabVertex {
                position: p.to_array(),
                normal: world_n.to_array(),
                uv,
                tangent: [tangent_dir.x, tangent_dir.y, tangent_dir.z, 1.0],
                color: [1.0; 4],
                joints: [0; 4],
                weights: [0.0; 4],
            });
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
}
