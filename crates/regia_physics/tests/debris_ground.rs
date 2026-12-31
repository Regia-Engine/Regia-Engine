// SPDX-License-Identifier: MPL-2.0
//! Narrow convex debris against fixed support through the default physics backend.

use regia_core::math::Vec3;
use regia_phys_core::constants::LINEAR_SLOP;
use regia_physics::{BodyDescriptor, ColliderDescriptor, ColliderShape, PhysicsWorld};

// Nine points from wall chunk 26 of the destruction lab. Two hull faces meet along a split edge.
const CHUNK: &[[f32; 3]] = &[
    [0.089809775, -0.4340058, -0.18019705],
    [0.3154223, 0.2833233, -0.18019705],
    [-0.38881016, -0.17368126, -0.18019705],
    [-0.4361055, 0.029331982, -0.18019705],
    [-0.017641068, 0.42901587, -0.18019705],
    [-0.11999571, -0.3312462, 0.21980296],
    [-0.24804437, 0.21839976, 0.21980296],
    [0.05011618, -0.41529685, -0.07872168],
    [-0.33273244, -0.20655113, -0.096752346],
];

fn check_ground(ground: ColliderShape, ground_y: f32, clearance: f32, speed: f32) {
    let mut physics = PhysicsWorld::default();
    let fixed = physics.spawn_body(&BodyDescriptor::static_body().with_translation(Vec3::Y * ground_y));
    physics
        .spawn_collider(&ColliderDescriptor::new(ground), Some(fixed))
        .expect("ground shape");
    let points: Vec<Vec3> = CHUNK.iter().copied().map(Vec3::from_array).collect();
    let bottom = points.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
    let at = Vec3::new(-1.0, clearance - bottom, 0.25);
    let body = physics.spawn_body(
        &BodyDescriptor::dynamic()
            .with_translation(at)
            .with_linear_velocity(-Vec3::Y * speed),
    );
    let hull = ColliderShape::ConvexHull {
        points: points.clone(),
    };
    physics
        .spawn_collider(&ColliderDescriptor::new(hull).with_mass(258.5), Some(body))
        .expect("debris hull");
    let mut landed = false;
    for tick in 1..=120 {
        physics.step_simulation(Vec3::new(0.0, -9.81, 0.0), 1.0 / 60.0);
        let pose = physics.body_snapshot(body).expect("debris body");
        let (t, q) = (pose.translation, pose.rotation);
        assert!(t.is_finite() && q.is_finite(), "tick {tick}, pose={t:?} {q:?}");
        let lowest = points
            .iter()
            .map(|p| (t + q * *p).y)
            .fold(f32::INFINITY, f32::min);
        assert!(
            lowest >= -LINEAR_SLOP,
            "tick {tick}, bottom={lowest}, center={t:?}"
        );
        landed |= lowest <= LINEAR_SLOP;
    }
    assert!(landed, "the debris must reach the ground");
    let state = physics.save_backend_state().expect("save debris world");
    physics
        .restore_backend_state(&state)
        .expect("restore debris world");
}

#[test]
fn resting_convex_debris_stays_on_a_static_slab() {
    check_ground(
        ColliderShape::Box {
            half_extents: Vec3::new(40.0, 0.5, 40.0),
        },
        -0.5,
        0.002,
        0.0,
    );
}

#[test]
fn fast_convex_debris_stays_above_a_heightfield() {
    check_ground(
        ColliderShape::HeightField {
            nx: 3,
            nz: 3,
            heights: vec![0.0; 9],
            scale: Vec3::new(80.0, 1.0, 80.0),
        },
        0.0,
        0.4,
        48.0,
    );
}

#[test]
fn fast_convex_debris_stays_above_a_trimesh() {
    check_ground(
        ColliderShape::TriMesh {
            vertices: vec![
                Vec3::new(-40.0, 0.0, -40.0),
                Vec3::new(-40.0, 0.0, 40.0),
                Vec3::new(40.0, 0.0, 40.0),
                Vec3::new(40.0, 0.0, -40.0),
            ],
            indices: vec![[0, 1, 2], [0, 2, 3]],
        },
        0.0,
        0.4,
        48.0,
    );
}
