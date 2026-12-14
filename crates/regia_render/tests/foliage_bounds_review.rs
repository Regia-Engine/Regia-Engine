// SPDX-License-Identifier: MPL-2.0
//! Review regressions for spec 141 § 8.4: transfer the nearest surface's motion to each LOD.

use regia_render::foliage_dynamics::system::bind_plant_lod_mesh;
use regia_render::{CpuMesh, LabVertex};

fn vertex(position: [f32; 3], joint: u32) -> LabVertex {
    let mut v = LabVertex::from_pos_normal_uv(position, [0.0, 0.0, 1.0], [0.0; 2]);
    v.joints = [joint, 0, 0, 0];
    v.weights = [1.0, 0.0, 0.0, 0.0];
    v
}

#[test]
fn lod_binding_uses_the_nearest_surface_even_when_its_corners_are_farther_away() {
    // The LOD vertex is exactly on a broad leaf (joint 1). A second leaf (joint 2) sits
    // 10 cm behind it, with a corner nearer than any corner of the broad leaf. Its
    // vertex must not steal the binding from the surface on which the LOD vertex lies.
    let reference = CpuMesh {
        vertices: vec![
            vertex([-1.0, -1.0, 0.0], 1),
            vertex([1.0, -1.0, 0.0], 1),
            vertex([0.0, 1.0, 0.0], 1),
            vertex([0.0, 0.0, 0.1], 2),
            vertex([0.1, 0.0, 0.1], 2),
            vertex([0.0, 0.1, 0.1], 2),
        ],
        indices: vec![0, 1, 2, 3, 4, 5],
    };
    let mut lod = CpuMesh {
        vertices: vec![vertex([0.0; 3], 0)],
        indices: Vec::new(),
    };
    bind_plant_lod_mesh(&mut lod, &reference);
    // Translate joint 2 by 1 cm while joint 1 remains still. At z = -4 m, 1080p and
    // 45-degree vertical FOV this wrong binding causes a 3.26 px LOD switch pop.
    let wrong_weight: f32 = lod.vertices[0]
        .joints
        .iter()
        .zip(lod.vertices[0].weights)
        .filter(|(joint, _)| **joint == 2)
        .map(|(_, weight)| weight)
        .sum();
    let screen_jump = wrong_weight * 0.01 * 1080.0 / (8.0 * (std::f32::consts::FRAC_PI_4 * 0.5).tan());
    assert!(
        screen_jump < 0.5,
        "LOD vertex lies on joint 1's surface, but got {:?}/{:?}: {screen_jump} px pop",
        lod.vertices[0].joints,
        lod.vertices[0].weights,
    );
}

#[test]
fn lod_binding_bvh_matches_bruteforce_and_breaks_ties_to_lower_triangle() {
    // Two coplanar overlapping triangles (index 0 on joint 3, index 1 on joint 4) plus a nearby
    // small leaf whose corner is closer than any corner of the broad leaves.
    let reference = CpuMesh {
        vertices: vec![
            vertex([-2.0, -2.0, 0.0], 3),
            vertex([2.0, -2.0, 0.0], 3),
            vertex([0.0, 2.0, 0.0], 3),
            vertex([-2.0, -2.0, 0.0], 4),
            vertex([2.0, -2.0, 0.0], 4),
            vertex([0.0, 2.0, 0.0], 4),
            vertex([0.0, 0.0, 0.05], 5),
            vertex([0.05, 0.0, 0.05], 5),
            vertex([0.0, 0.05, 0.05], 5),
        ],
        indices: vec![0, 1, 2, 3, 4, 5, 6, 7, 8],
    };
    let mut lod = CpuMesh {
        vertices: vec![vertex([0.0, 0.0, 0.0], 0), vertex([0.01, 0.01, 0.04], 0)],
        indices: Vec::new(),
    };
    bind_plant_lod_mesh(&mut lod, &reference);
    // Point on both coplanar broad triangles breaks the tie to lower triangle index (joint 3).
    assert_eq!(lod.vertices[0].joints[0], 3);
    assert!((lod.vertices[0].weights[0] - 1.0).abs() < 1e-6);
    // Point 1 cm from the small leaf (z = 0.05) and 4 cm from the broad leaf binds to joint 5.
    assert_eq!(lod.vertices[1].joints[0], 5);
    assert!((lod.vertices[1].weights[0] - 1.0).abs() < 1e-6);
}
