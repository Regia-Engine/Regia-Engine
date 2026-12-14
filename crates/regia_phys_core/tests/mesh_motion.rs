// SPDX-License-Identifier: MPL-2.0
//! Moving kinematic mesh children retain collision with a stationary convex body.
use regia_phys_core::contact::sim::{ContactBody, ContactShape, ContactSim};
use regia_phys_core::geom::mesh::{Mesh, MeshDef};
use regia_phys_core::linalg::{Quaternion, Transform};
use regia_phys_core::narrow::hull::Sphere;
use regia_phys_core::{Material, PortableTrig, Shape, Vec3};

fn body(transform: Transform) -> ContactBody {
    ContactBody {
        transform,
        center: transform.p,
        local_center: Vec3::ZERO,
        max_extent: Vec3::new(1.0, 1.0, 1.0),
        is_static: false,
        is_fast: false,
    }
}

#[test]
fn moving_mesh_child_replaces_cached_patch_under_stationary_sphere() {
    let vertices = [
        Vec3::new(-1.0, 0.0, -1.0),
        Vec3::new(-1.0, 0.0, 1.0),
        Vec3::new(1.0, 0.0, -1.0),
        Vec3::new(9.0, 0.0, -1.0),
        Vec3::new(9.0, 0.0, 1.0),
        Vec3::new(11.0, 0.0, -1.0),
    ];
    let mesh =
        Shape::Mesh(Mesh::build(&MeshDef::new(&vertices, &[0, 1, 2, 3, 4, 5])).expect("valid test fixture"));
    let sphere = Shape::Sphere(Sphere {
        center: Vec3::ZERO,
        radius: 0.5,
    });
    let a = ContactShape {
        shape: &mesh,
        material: Material::default(),
        enable_hit_events: false,
    };
    let b = ContactShape {
        shape: &sphere,
        material: Material::default(),
        enable_hit_events: false,
    };
    let child = Transform {
        p: Vec3::new(4.0, 0.0, 3.0),
        q: Quaternion::from_axis_angle(Vec3::new(0.0, 1.0, 0.0), 0.7, &PortableTrig),
    };
    let stationary = body(Transform::from_translation(
        child.apply(Vec3::new(-0.5, 0.49, -0.5)),
    ));
    let mut sim = ContactSim::new(true, true);
    assert!(sim.update_with_local_transforms(
        a,
        &body(Transform::IDENTITY),
        Some(child),
        b,
        &stationary,
        None
    ));
    let original = sim.manifolds()[0].points[0].triangle_index;
    let moved = body(Transform::from_translation(
        child.apply(Vec3::new(-10.0, 0.0, 0.0)) - child.p,
    ));
    assert!(sim.update_with_local_transforms(a, &moved, Some(child), b, &stationary, None));
    for manifold in sim.manifolds() {
        assert!(manifold.normal.y > 0.99);
        for point in &manifold.points[..manifold.point_count] {
            assert_ne!(point.triangle_index, original);
        }
    }
}
