// SPDX-License-Identifier: MPL-2.0
//! Per-body mass source and scale: an override survives shape, density and (without rescale)
//! scale changes; a derived body recomputes from its scaled shape; an override with rescale
//! follows the documented volume formula; spheres take only a uniform scale.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::body::scale_mass_data;
use regia_phys_core::float::det_max;
use regia_phys_core::linalg::Mat3;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, MassData, MassSource, ScaleError, Shape, ShapeDef, Vec3, World, WorldDef,
};

fn world_with(shape: Shape) -> (World, BodyId) {
    let mut world = World::new(WorldDef::default());
    let id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 3.0, 0.0),
            ShapeDef::new(shape),
        ))
        .unwrap();
    (world, id)
}

fn near(a: f32, b: f32, rel: f32) -> bool {
    (a - b).abs() <= rel * det_max(det_max(a.abs(), b.abs()), 1.0e-6)
}

fn mat_near(a: Mat3, b: Mat3, rel: f32) -> bool {
    let scale = [a.cx, a.cy, a.cz, b.cx, b.cy, b.cz]
        .iter()
        .map(|c| det_max(det_max(c.x.abs(), c.y.abs()), c.z.abs()))
        .fold(0.0f32, det_max);
    [(a.cx, b.cx), (a.cy, b.cy), (a.cz, b.cz)].iter().all(|(u, v)| {
        (u.x - v.x).abs() <= rel * scale
            && (u.y - v.y).abs() <= rel * scale
            && (u.z - v.z).abs() <= rel * scale
    })
}

fn bits(m: MassData) -> [u32; 13] {
    let i = m.inertia;
    [
        m.mass.to_bits(),
        m.center.x.to_bits(),
        m.center.y.to_bits(),
        m.center.z.to_bits(),
        i.cx.x.to_bits(),
        i.cx.y.to_bits(),
        i.cx.z.to_bits(),
        i.cy.x.to_bits(),
        i.cy.y.to_bits(),
        i.cy.z.to_bits(),
        i.cz.x.to_bits(),
        i.cz.y.to_bits(),
        i.cz.z.to_bits(),
    ]
}

fn custom() -> MassData {
    MassData {
        mass: 7.0,
        center: Vec3::new(0.1, -0.2, 0.05),
        inertia: Mat3 {
            cx: Vec3::new(2.0, 0.1, 0.0),
            cy: Vec3::new(0.1, 3.0, 0.2),
            cz: Vec3::new(0.0, 0.2, 4.0),
        },
    }
}

/// `set_mass_data` makes an override that a geometry or density change leaves exactly in place.
#[test]
fn override_survives_shape_change() {
    let (mut world, id) = world_with(Shape::cuboid(0.5, 0.5, 0.5));
    assert_eq!(world.body_mass_source(id), MassSource::Derived);
    world.set_mass_data(id, custom());
    assert_eq!(
        world.body_mass_source(id),
        MassSource::Override {
            data: custom(),
            rescale: false
        }
    );
    world.set_body_geometry(id, Shape::cuboid(1.0, 2.0, 0.5)).unwrap();
    assert_eq!(bits(world.body_mass_data(id)), bits(custom()));
    assert!(world.set_body_density(id, 5.0));
    assert_eq!(bits(world.body_mass_data(id)), bits(custom()));
    world.step(1.0 / 60.0);
    world.validate().unwrap();
    assert_eq!(bits(world.body_mass_data(id)), bits(custom()));
}

/// A derived body's mass follows its density; the geometry change recomputes it too.
#[test]
fn derived_recomputes_on_density_change() {
    let (mut world, id) = world_with(Shape::cuboid(0.5, 0.5, 0.5));
    let m1 = world.body_mass_data(id).mass;
    assert!(near(m1, 1.0, 1.0e-5), "unit cube at density 1: {m1}");
    assert!(world.set_body_density(id, 2.0));
    assert!(near(world.body_mass_data(id).mass, 2.0 * m1, 1.0e-6));
    world.set_body_geometry(id, Shape::cuboid(1.0, 0.5, 0.5)).unwrap();
    assert!(near(world.body_mass_data(id).mass, 4.0 * m1, 1.0e-5));
    assert!(!world.set_body_density(id, 0.0), "density must be positive");
    assert!(!world.set_body_density(id, f32::NAN));
}

/// A 2x uniform scale of a derived box gives 8x the mass and 32x the inertia.
#[test]
fn scale_rescales_derived() {
    let (mut world, id) = world_with(Shape::cuboid(0.5, 0.5, 0.5));
    let unit = world.body_mass_data(id);
    world.set_body_scale(id, Vec3::new(2.0, 2.0, 2.0)).unwrap();
    let scaled = world.body_mass_data(id);
    assert!(
        near(scaled.mass, 8.0 * unit.mass, 1.0e-5),
        "{} vs {}",
        scaled.mass,
        unit.mass
    );
    assert!(near(scaled.inertia.cx.x, 32.0 * unit.inertia.cx.x, 1.0e-4));
    assert_eq!(world.body_scale(id), Vec3::new(2.0, 2.0, 2.0));
    // Scales do not compound: each call scales the base geometry.
    world.set_body_scale(id, Vec3::new(2.0, 2.0, 2.0)).unwrap();
    assert!(near(world.body_mass_data(id).mass, scaled.mass, 1.0e-6));
    world.set_body_scale(id, Vec3::new(1.0, 1.0, 1.0)).unwrap();
    assert_eq!(
        bits(world.body_mass_data(id)),
        bits(unit),
        "unit scale restores the base"
    );
    world.step(1.0 / 60.0);
    world.validate().unwrap();
}

/// With rescale the override follows `k = sx*sy*sz`, `center' = S*center` and the second-moment
/// rule; for the box's own derived data it matches the derived data of the scaled box.
#[test]
fn override_rescale_true_scales_by_volume() {
    let (mut world, id) = world_with(Shape::cuboid(0.5, 0.5, 0.5));
    let unit = world.body_mass_data(id);
    assert!(world.set_mass_override(id, unit, true));
    let s = Vec3::new(2.0, 3.0, 4.0);
    world.set_body_scale(id, s).unwrap();
    let got = world.body_mass_data(id);
    assert_eq!(bits(got), bits(scale_mass_data(unit, s)));
    assert!(near(got.mass, 24.0 * unit.mass, 1.0e-6));

    let (mut reference, rid) = world_with(Shape::cuboid(1.0, 1.5, 2.0));
    let derived = reference.body_mass_data(rid);
    assert!(near(got.mass, derived.mass, 1.0e-5));
    assert!(
        mat_near(got.inertia, derived.inertia, 1.0e-4),
        "{:?} vs {:?}",
        got.inertia,
        derived.inertia
    );
    reference.step(1.0 / 60.0);

    // An off-center override scales its center per axis.
    assert!(world.set_mass_override(id, custom(), true));
    let got = world.body_mass_data(id);
    let c = custom().center;
    assert_eq!(got.center, Vec3::new(c.x * s.x, c.y * s.y, c.z * s.z));
    assert!(near(got.mass, 24.0 * custom().mass, 1.0e-6));
}

/// Without rescale the override keeps the caller's values exactly at every scale.
#[test]
fn override_rescale_false_keeps_mass() {
    let (mut world, id) = world_with(Shape::cuboid(0.5, 0.5, 0.5));
    assert!(world.set_mass_override(id, custom(), false));
    for s in [Vec3::new(2.0, 2.0, 2.0), Vec3::new(0.5, 3.0, 1.25)] {
        world.set_body_scale(id, s).unwrap();
        assert_eq!(bits(world.body_mass_data(id)), bits(custom()));
    }
    world.step(1.0 / 60.0);
    world.validate().unwrap();
}

/// Spheres and capsules take only a uniform scale; a rejected scale changes nothing.
#[test]
fn nonuniform_scale_on_sphere_rejected() {
    let (mut world, id) = world_with(Shape::sphere(Vec3::ZERO, 0.5));
    let before = world.body_mass_data(id);
    assert_eq!(
        world.set_body_scale(id, Vec3::new(1.0, 2.0, 1.0)),
        Err(ScaleError::NonUniformOnRound)
    );
    assert_eq!(bits(world.body_mass_data(id)), bits(before));
    assert_eq!(world.body_scale(id), Vec3::new(1.0, 1.0, 1.0));
    for bad in [
        Vec3::new(0.0, 1.0, 1.0),
        Vec3::new(-1.0, -1.0, -1.0),
        Vec3::new(f32::NAN, 1.0, 1.0),
    ] {
        assert_eq!(world.set_body_scale(id, bad), Err(ScaleError::InvalidScale));
    }
    world.set_body_scale(id, Vec3::new(2.0, 2.0, 2.0)).unwrap();
    assert!(near(world.body_mass_data(id).mass, 8.0 * before.mass, 1.0e-5));

    let (mut world, cap) = world_with(Shape::capsule(
        Vec3::new(0.0, -0.5, 0.0),
        Vec3::new(0.0, 0.5, 0.0),
        0.25,
    ));
    assert_eq!(
        world.set_body_scale(cap, Vec3::new(2.0, 1.0, 1.0)),
        Err(ScaleError::NonUniformOnRound)
    );
    world.set_body_scale(cap, Vec3::new(0.5, 0.5, 0.5)).unwrap();
}

/// Clearing an override returns the body to the mass its scaled shape derives.
#[test]
fn clear_override_returns_to_derived() {
    let (mut world, id) = world_with(Shape::cuboid(0.5, 0.5, 0.5));
    let derived = world.body_mass_data(id);
    world.set_mass_data(id, custom());
    assert!(world.clear_mass_override(id));
    assert_eq!(world.body_mass_source(id), MassSource::Derived);
    assert_eq!(bits(world.body_mass_data(id)), bits(derived));

    world.set_body_scale(id, Vec3::new(2.0, 1.0, 1.0)).unwrap();
    let scaled_derived = world.body_mass_data(id);
    assert!(world.set_mass_override(id, custom(), true));
    assert!(world.clear_mass_override(id));
    assert_eq!(bits(world.body_mass_data(id)), bits(scaled_derived));
}

/// A scale at which a rescaling override overflows (the inertia grows as `s^5`) is rejected
/// before anything changes: the body keeps its scale, geometry and mass, and a rescale-free
/// override takes the same scale.
#[test]
fn scale_that_overflows_a_rescaling_override_is_rejected() {
    let (mut world, id) = world_with(Shape::sphere(Vec3::ZERO, 0.5));
    assert!(world.set_mass_override(id, custom(), true));
    let before = world.body_mass_data(id);
    let huge = Vec3::new(1.0e9, 1.0e9, 1.0e9);
    assert!(
        !scale_mass_data(custom(), huge).inertia.cx.is_finite(),
        "the fixture overflows"
    );
    assert_eq!(world.set_body_scale(id, huge), Err(ScaleError::InvalidScale));
    assert_eq!(world.body_scale(id), Vec3::new(1.0, 1.0, 1.0));
    assert_eq!(bits(world.body_mass_data(id)), bits(before));
    assert_eq!(
        world.set_body_geometry(id, Shape::sphere(Vec3::ZERO, 0.25)),
        Ok(()),
        "a geometry change at the current scale still applies"
    );
    world.set_body_scale(id, Vec3::new(2.0, 2.0, 2.0)).unwrap();
    assert_eq!(world.set_body_scale(id, huge), Err(ScaleError::InvalidScale));
    assert_eq!(world.body_scale(id), Vec3::new(2.0, 2.0, 2.0));

    assert!(world.set_mass_override(id, custom(), false));
    world.set_body_scale(id, huge).unwrap();
    assert_eq!(bits(world.body_mass_data(id)), bits(custom()));
}
