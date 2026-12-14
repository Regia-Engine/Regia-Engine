// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for mesh, height-field, and compound narrowphase contacts (ADR-14294):
//!
//! - Acceptance 3: Ghost collisions (box, capsule, non-box hull sliding at 5 m/s with zero
//!   friction for 20 m over a flat 1 m mesh and a flat 1 m height grid).
//! - Acceptance 4: Mesh drop (wave terrain with dropped boxes, capsules, and spheres; no body
//!   below the mesh). The coasting capsule's mean deceleration over steps 480 to 600 matches the
//!   rolling-resistance derivation, and every dynamic body then stays at or under 0.05 m/s for 60
//!   steps starting at the derived rest step plus the stated margin (ADR-15087).
//! - Acceptance 5: Manifold cap (4 m box resting on 0.25 m triangles keeps `<= 8` manifolds and
//!   rests within 1 mm from step 300 to step 3,600).
//! - Acceptance 6: Compound L-shape resting on a half-space and on a mesh, keeping separate child
//!   contacts/manifolds and warm-start impulses across steps.
//! - Acceptance 7: Floor agreement (1 m box on flat plateau of a height grid sits within
//!   `LINEAR_SLOP` (5 mm) of the grid's own height query under every bottom corner).
//! - Acceptance 9: Strict goldens for scenes 3-6, identical under `Mode::Fast`.

use std::sync::Arc;

use regia_phys_core::constants::{LINEAR_SLOP, MAX_MANIFOLDS, MESH_REST_OFFSET};
use regia_phys_core::geom::compound::{Compound, CompoundChild};
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::mesh::{Mesh, MeshData};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::linalg::Transform;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::narrow::vec_math::abs_f;
use regia_phys_core::{
    BodyDef, BodyId, BodyType, DetMath, Material, Mode, PortableTrig, Shape, ShapeDef, StateHash, Vec3,
    World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Regular hexagonal prism centered at the origin with half-height `hy` and circumradius `r`.
fn hex_prism_hull(r: f32, hy: f32) -> Hull {
    let mut points = Vec::with_capacity(12);
    let step = 2.0 * regia_phys_core::constants::PI / 6.0;
    for i in 0..6 {
        let angle = step * i as f32;
        let x = r * DetMath::cos(&PortableTrig, angle);
        let z = r * DetMath::sin(&PortableTrig, angle);
        points.push(Vec3::new(x, -hy, z));
    }
    for i in 0..6 {
        let angle = step * i as f32;
        let x = r * DetMath::cos(&PortableTrig, angle);
        let z = r * DetMath::sin(&PortableTrig, angle);
        points.push(Vec3::new(x, hy, z));
    }

    let mut tris = Vec::new();
    // Bottom cap (outward normal -Y, CCW when viewed from below).
    for i in 1..5 {
        tris.push([0u32, i as u32, (i + 1) as u32]);
    }
    // Top cap (outward normal +Y, CCW when viewed from above).
    for i in 1..5 {
        tris.push([6u32, (6 + i + 1) as u32, (6 + i) as u32]);
    }
    // Side quads (outward normals).
    for i in 0..6 {
        let next = (i + 1) % 6;
        let b0 = i as u32;
        let b1 = next as u32;
        let t0 = (6 + i) as u32;
        let t1 = (6 + next) as u32;
        tris.push([b0, t0, t1]);
        tris.push([b0, t1, b1]);
    }

    Hull::from_triangles(&points, &tris).expect("valid hex prism hull")
}

/// Builds a ghost-collision scene with a box, a capsule, and a hexagonal-prism hull sliding at
/// 5 m/s with zero friction across a flat 1 m surface (mesh when `use_height_grid == false`,
/// height grid when `true`).
fn run_ghost_scene(mode: Mode, use_height_grid: bool) -> u64 {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });

    let frictionless = Material {
        friction: 0.0,
        restitution: 0.0,
        rolling_resistance: 0.0,
        tangent_velocity: Vec3::ZERO,
    };

    let ground_shape = if use_height_grid {
        let cols = 33usize;
        let rows = 15usize;
        let frame = GridFrame {
            origin: [-16.0, -7.0],
            spacing: 1.0,
            height_scale: 1.0,
            ..GridFrame::default()
        };
        let grid = HeightGrid::new(
            frame,
            HeightInterp::two_triangle(Diagonal::Rising),
            cols,
            rows,
            vec![0.0; cols * rows],
        )
        .expect("flat height grid");
        Shape::height_field(HeightField::from_grid(grid).expect("triangle grid"))
    } else {
        let data = MeshData::create_grid(32, 14, 1.0, 1, true).expect("flat 1 m mesh");
        Shape::mesh(Mesh::from_data(Arc::new(data)))
    };

    let mut ground_def = BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(ground_shape));
    ground_def.shape.material = frictionless;
    world.create_body(&ground_def).expect("ground");

    let start_x = -12.0f32;
    let speed = 5.0f32;

    let specs: [(&str, Shape, f32, f32); 3] = [
        ("box", Shape::cuboid(0.5, 0.5, 0.5), 0.5, -3.5),
        (
            "capsule",
            Shape::capsule(Vec3::new(-0.4, 0.0, 0.0), Vec3::new(0.4, 0.0, 0.0), 0.3),
            0.3,
            0.0,
        ),
        ("hull", Shape::Hull(hex_prism_hull(0.5, 0.4)), 0.4, 3.5),
    ];

    let mut sliders: Vec<(&str, BodyId)> = Vec::with_capacity(3);
    for (name, shape, half_h, z) in specs {
        let mut def = BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(start_x, half_h + MESH_REST_OFFSET, z),
            ShapeDef::new(shape),
        );
        def.shape.material = frictionless;
        def.linear_velocity = Vec3::new(speed, 0.0, 0.0);
        def.enable_sleep = false;
        let id = world.create_body(&def).expect("slider");
        sliders.push((name, id));
    }

    // 240 steps @ 60 Hz = 4.0 s * 5 m/s = 20.0 m travel.
    for step in 0..240 {
        world.step(DT);
        assert_eq!(world.validate(), Ok(()), "step {step}");

        for &(name, id) in &sliders {
            let v = world.linear_velocity(id);
            let spd = v.length();
            assert!(
                abs_f(v.y) <= 1.0e-3,
                "ghost collision vertical vel on {name} (height_grid={use_height_grid}) step {step}: vy={}",
                v.y
            );
            assert!(
                abs_f(v.z) <= 1.0e-3,
                "ghost collision sideways vel on {name} (height_grid={use_height_grid}) step {step}: vz={}",
                v.z
            );
            assert!(
                abs_f(spd - speed) <= 0.001 * speed,
                "speed drift on {name} (height_grid={use_height_grid}) step {step}: speed={spd} (expected {speed})"
            );
        }
    }

    for &(name, id) in &sliders {
        let traveled = world.position(id).x - start_x;
        assert!(
            traveled >= 19.95,
            "{name} traveled {traveled} m (< 19.95 m) on height_grid={use_height_grid}"
        );
    }

    world.state_hash()
}

/// Analytical height of `MeshData::create_wave` at world `(x, z)` via vertical ray cast against the
/// mesh itself (exact surface height at that column).
fn mesh_surface_height(mesh: &Mesh, x: f32, z: f32) -> f32 {
    let hit = mesh.ray_cast(Vec3::new(x, 20.0, z), Vec3::new(0.0, -40.0, 0.0), 1.0);
    assert!(hit.hit, "vertical ray missed wave mesh at ({x}, {z})");
    hit.point.y
}

/// Builds and runs the wave-mesh drop scene (Acceptance 4).
fn run_mesh_drop_scene(mode: Mode) -> u64 {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });

    let wave_data = MeshData::create_wave(32, 32, 1.0, 0.6, 0.08, 0.08).expect("wave mesh");
    let mesh = Mesh::from_data(Arc::new(wave_data));

    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::mesh(mesh.clone())),
        ))
        .expect("wave ground");

    let mut dynamic_bodies: Vec<BodyId> = Vec::new();
    let grid_coords = [-4.5f32, -1.5, 1.5, 4.5];
    let mut kind_idx = 0usize;
    for &gx in &grid_coords {
        for &gz in &grid_coords {
            let surface_y = mesh_surface_height(&mesh, gx, gz);
            let shape = match kind_idx % 3 {
                0 => Shape::cuboid(0.4, 0.4, 0.4),
                1 => Shape::capsule(Vec3::new(-0.3, 0.0, 0.0), Vec3::new(0.3, 0.0, 0.0), 0.3),
                _ => Shape::sphere(Vec3::ZERO, 0.4),
            };
            kind_idx += 1;
            let mut def = BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(gx, surface_y + 1.8, gz),
                ShapeDef::new(shape),
            );
            def.shape.material.friction = 0.7;
            def.shape.material.rolling_resistance = 0.05;
            def.linear_damping = 0.1;
            def.angular_damping = 0.1;
            dynamic_bodies.push(world.create_body(&def).expect("dropped body"));
        }
    }

    // Grid index 10 is the x-axis capsule (kind % 3 == 1) spawned at (1.5, _, 1.5). Its coast is
    // the case ADR-15087 derives.
    let coast_capsule = dynamic_bodies[10];
    let mut coast_speed_480 = 0.0f32;
    let mut coast_speed_600 = 0.0f32;

    // 60 steps, the same rest length as before. The start is the derived first rest step (603)
    // plus a 12-step margin, not a longer run fitted to a later observed stop.
    const REST_WINDOW_START: usize = 615;
    const REST_WINDOW_STEPS: usize = 60;
    const RUN_STEPS: usize = REST_WINDOW_START + REST_WINDOW_STEPS;

    for step in 0..RUN_STEPS {
        world.step(DT);
        if step.is_multiple_of(60) {
            assert_eq!(world.validate(), Ok(()), "mesh_drop validate step {step}");
        }

        if step == 480 {
            coast_speed_480 = world.linear_velocity(coast_capsule).length();
        }
        if step == 600 {
            coast_speed_600 = world.linear_velocity(coast_capsule).length();
        }

        for &id in &dynamic_bodies {
            let p = world.center_of_mass(id);
            let h = mesh_surface_height(&mesh, p.x, p.z);
            assert!(
                p.y >= h,
                "body {id:?} fell below mesh at step {step}: y={} < surface={h}",
                p.y
            );
            if step >= REST_WINDOW_START {
                let speed = world.linear_velocity(id).length();
                assert!(
                    speed <= 0.05,
                    "body {id:?} still moving at step {step}: speed={speed}"
                );
            }
        }
    }

    // Mean dv/dt over the 120 steps from 480 to 600. The derived value is the clipped-centerline
    // soft-step model on this wave (ADR-15087): -0.1963 m/s². Tolerance 0.015 m/s² sits inside the
    // gap to a rolling clamp applied at a quarter of the per-substep limit, which the same model
    // puts 0.023 m/s² away.
    let coast_decel = (coast_speed_600 - coast_speed_480) / (120.0 * DT);
    const DERIVED_DECEL: f32 = -0.1963;
    const DECEL_TOLERANCE: f32 = 0.015;
    assert!(
        abs_f(coast_decel - DERIVED_DECEL) <= DECEL_TOLERANCE,
        "capsule coast decel {coast_decel} vs derived {DERIVED_DECEL} (speed {coast_speed_480} at step 480, {coast_speed_600} at step 600)"
    );

    world.state_hash()
}

/// Builds and runs the 4 m box on 0.25 m triangles manifold-cap scene (Acceptance 5).
fn run_manifold_cap_scene(mode: Mode) -> u64 {
    let mut world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });

    // 32 x 32 cells of 0.25 m = 8 m x 8 m (2,048 triangles); 4 m box covers 256 cells (512 tris).
    let mesh_data = MeshData::create_grid(32, 32, 0.25, 1, true).expect("0.25 m mesh");
    let mesh = Mesh::from_data(Arc::new(mesh_data));

    let ground = world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::mesh(mesh)),
        ))
        .expect("fine mesh");

    let mut box_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.55, 0.0),
        ShapeDef::new(Shape::cuboid(2.0, 0.5, 2.0)),
    );
    box_def.enable_sleep = false;
    let box_id = world.create_body(&box_def).expect("4 m box");

    let mut center_at_300 = Vec3::ZERO;
    let mut saw_contact = false;

    for step in 0..=3600 {
        world.step(DT);

        let manifolds = world.manifolds(ground, box_id);
        assert!(
            manifolds.len() <= MAX_MANIFOLDS,
            "step {step}: {} manifolds > {MAX_MANIFOLDS}",
            manifolds.len()
        );
        if !manifolds.is_empty() {
            saw_contact = true;
        }

        if step == 300 {
            center_at_300 = world.center_of_mass(box_id);
        }
        if step >= 300 {
            let lin = world.linear_velocity(box_id).length();
            let ang = world.angular_velocity(box_id).length();
            assert!(
                lin <= 0.05 && ang <= 0.05,
                "4 m box moving at step {step}: lin={lin}, ang={ang}"
            );
            let drift = (world.center_of_mass(box_id) - center_at_300).length();
            assert!(
                drift < 0.001,
                "4 m box drifted {drift} m (>= 1 mm) by step {step}"
            );
        }
    }

    assert!(saw_contact, "4 m box never touched the 0.25 m mesh");
    assert_eq!(world.validate(), Ok(()));

    // Also verify the 8-manifold cap directly on a faceted bowl/wave of 0.25 m triangles where
    // more than 8 distinct triangle normals contact the 4 m box simultaneously.
    let bumpy_data = MeshData::create_wave(32, 32, 0.25, 0.08, 0.8, 0.8).expect("bumpy 0.25 m mesh");
    let bumpy_mesh = Mesh::from_data(Arc::new(bumpy_data));
    let mut bumpy_world = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    let bumpy_ground = bumpy_world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::mesh(bumpy_mesh)),
        ))
        .expect("bumpy ground");
    let bumpy_box = bumpy_world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 0.6, 0.0),
            ShapeDef::new(Shape::cuboid(2.0, 0.5, 2.0)),
        ))
        .expect("bumpy box");
    let mut max_manifolds_seen = 0usize;
    for _ in 0..120 {
        bumpy_world.step(DT);
        let n = bumpy_world.manifolds(bumpy_ground, bumpy_box).len();
        assert!(n <= MAX_MANIFOLDS, "bumpy mesh exceeded MAX_MANIFOLDS: {n}");
        if n > max_manifolds_seen {
            max_manifolds_seen = n;
        }
    }
    assert!(
        (2..=MAX_MANIFOLDS).contains(&max_manifolds_seen),
        "expected multi-manifold contact on bumpy mesh, saw max {max_manifolds_seen}"
    );

    world.state_hash()
}

/// Builds an L-shape compound of three 1 m boxes:
/// - child 0: `(0, 0, 0)`
/// - child 1: `(1, 0, 0)`
/// - child 2: `(0, 1, 0)`
fn l_shape_compound() -> Shape {
    let children = vec![
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::from_translation(Vec3::new(0.0, 0.0, 0.0)),
        ),
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
        ),
        CompoundChild::new(
            Shape::cuboid(0.5, 0.5, 0.5),
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        ),
    ];
    Shape::compound(Compound::new(children).expect("L-shape compound"))
}

/// Runs the compound L-shape acceptance scene on both a `HalfSpace` ground and a `Mesh` ground
/// (Acceptance 6).
fn run_compound_scene(mode: Mode) -> u64 {
    // Part A: L-shape resting on HalfSpace ground.
    let mut world_ground = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    let plane = world_ground
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("half-space ground");

    let mut l_def = BodyDef::new(
        BodyType::Dynamic,
        Vec3::new(0.0, 0.65, 0.0),
        ShapeDef::new(l_shape_compound()),
    );
    l_def.enable_sleep = false;
    let l_ground = world_ground.create_body(&l_def).expect("L on ground");

    // Part B: L-shape resting on Mesh ground.
    let mut world_mesh = World::new(WorldDef {
        mode,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    let mesh_data = MeshData::create_grid(12, 12, 1.0, 1, true).expect("1 m mesh");
    let mesh_ground = world_mesh
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::mesh(Mesh::from_data(Arc::new(mesh_data)))),
        ))
        .expect("mesh ground");
    let l_mesh = world_mesh.create_body(&l_def).expect("L on mesh");

    let mut persisted_both_ground = false;
    let mut persisted_both_mesh = false;

    for step in 0..300 {
        world_ground.step(DT);
        world_mesh.step(DT);

        if step >= 120 {
            let contacts_g = world_ground.contacts_between(l_ground, plane);
            let mut c0_warm = false;
            let mut c1_warm = false;
            for (child_l, _child_g, manifolds) in &contacts_g {
                for m in *manifolds {
                    let has_warm = m.points().iter().any(|p| p.persisted && p.normal_impulse > 0.0);
                    if *child_l == 0 && has_warm {
                        c0_warm = true;
                    }
                    if *child_l == 1 && has_warm {
                        c1_warm = true;
                    }
                }
            }
            if c0_warm && c1_warm {
                persisted_both_ground = true;
            }

            let contacts_m = world_mesh.contacts_between(l_mesh, mesh_ground);
            let mut m0_warm = false;
            let mut m1_warm = false;
            for (child_l, _child_m, manifolds) in &contacts_m {
                for m in *manifolds {
                    let has_warm = m.points().iter().any(|p| p.persisted && p.normal_impulse > 0.0);
                    if *child_l == 0 && has_warm {
                        m0_warm = true;
                    }
                    if *child_l == 1 && has_warm {
                        m1_warm = true;
                    }
                }
            }
            if m0_warm && m1_warm {
                persisted_both_mesh = true;
            }
        }
    }

    assert_eq!(world_ground.validate(), Ok(()));
    assert_eq!(world_mesh.validate(), Ok(()));
    assert!(
        persisted_both_ground,
        "compound children 0 and 1 did not both keep separate warm-started manifolds on half-space"
    );
    assert!(
        persisted_both_mesh,
        "compound children 0 and 1 did not both keep separate warm-started manifolds on mesh"
    );

    assert!(
        world_ground.linear_velocity(l_ground).length() <= 0.05,
        "L-shape did not rest on half-space"
    );
    assert!(
        world_mesh.linear_velocity(l_mesh).length() <= 0.05,
        "L-shape did not rest on mesh"
    );

    // Combine both world hashes into one golden for scene 6.
    world_ground.state_hash() ^ world_mesh.state_hash().rotate_left(17)
}

#[test]
fn acceptance_3_ghost_collisions_mesh_and_height_grid() {
    let strict_mesh = run_ghost_scene(Mode::Strict, false);
    let fast_mesh = run_ghost_scene(Mode::Fast, false);
    assert_eq!(fast_mesh, strict_mesh, "Mode::Fast diverged on ghost mesh scene");

    let strict_grid = run_ghost_scene(Mode::Strict, true);
    let fast_grid = run_ghost_scene(Mode::Fast, true);
    assert_eq!(
        fast_grid, strict_grid,
        "Mode::Fast diverged on ghost height-grid scene"
    );

    let combined = strict_mesh ^ strict_grid.rotate_left(13);
    println!("PLATFORM LEGS: acceptance_3_ghost_collisions_mesh_and_height_grid {combined:#018x}");
    // Strict world hash after the `(R * I) * Rᵀ` inverse-inertia product (ADR-14732) and the
    // mesh-cache pose folded into the hash (ADR-14729). See ADR-15061.
    const GOLDEN: u64 = 0x96d2_08f8_645c_78cb;
    assert_eq!(combined, GOLDEN, "ghost collisions strict golden mismatch");
}

#[test]
fn acceptance_4_mesh_drop_settles_without_tunneling() {
    let strict = run_mesh_drop_scene(Mode::Strict);
    let fast = run_mesh_drop_scene(Mode::Fast);
    assert_eq!(fast, strict, "Mode::Fast diverged on mesh drop scene");
    println!("PLATFORM LEGS: acceptance_4_mesh_drop_settles_without_tunneling {strict:#018x}");
    // Strict world hash after the coast window in ADR-15087 (675 steps). The solver is unchanged;
    // the word moves because the run is longer than the 660-step pin.
    const GOLDEN: u64 = 0xc3be_7c84_8f2c_e714;
    assert_eq!(strict, GOLDEN, "mesh drop strict golden mismatch");
}

#[test]
fn acceptance_5_manifold_cap_and_rest() {
    let strict = run_manifold_cap_scene(Mode::Strict);
    let fast = run_manifold_cap_scene(Mode::Fast);
    assert_eq!(fast, strict, "Mode::Fast diverged on manifold cap scene");
    println!("PLATFORM LEGS: acceptance_5_manifold_cap_and_rest {strict:#018x}");
    // Strict world hash after the `(R * I) * Rᵀ` inverse-inertia product (ADR-14732) and the
    // mesh-cache pose folded into the hash (ADR-14729). See ADR-15061.
    const GOLDEN: u64 = 0xb391_f3c7_26d6_caea;
    assert_eq!(strict, GOLDEN, "manifold cap strict golden mismatch");
}

#[test]
fn acceptance_6_compound_l_shape_on_ground_and_mesh() {
    let strict = run_compound_scene(Mode::Strict);
    let fast = run_compound_scene(Mode::Fast);
    assert_eq!(fast, strict, "Mode::Fast diverged on compound scene");
    println!("PLATFORM LEGS: acceptance_6_compound_l_shape_on_ground_and_mesh {strict:#018x}");
    // Strict world hash after the `(R * I) * Rᵀ` inverse-inertia product (ADR-14732) and the
    // mesh-cache pose folded into the hash (ADR-14729). See ADR-15061.
    const GOLDEN: u64 = 0x4ce6_ef10_2c3c_a371;
    assert_eq!(strict, GOLDEN, "compound strict golden mismatch");
}

#[test]
fn acceptance_7_floor_agreement_height_grid() {
    let cols = 17usize;
    let rows = 17usize;
    let plateau_h = 2.35f32;
    let mut heights = vec![plateau_h; cols * rows];
    // Add gentle hills around the border while keeping the center flat at `plateau_h`.
    for r in 0..rows {
        for c in 0..cols {
            if r < 3 || r >= rows - 3 || c < 3 || c >= cols - 3 {
                heights[r * cols + c] = plateau_h + 0.5;
            }
        }
    }

    let frame = GridFrame {
        origin: [-8.0, -8.0],
        spacing: 1.0,
        height_scale: 1.0,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Rising),
        cols,
        rows,
        heights,
    )
    .expect("plateau height grid");
    let hf = HeightField::from_grid(grid.clone()).expect("triangle grid");

    let mut world = World::new(WorldDef {
        mode: Mode::Strict,
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });

    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::height_field(hf)),
        ))
        .expect("height field ground");

    let box_id = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.25, plateau_h + 0.75, -0.3),
            ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
        ))
        .expect("1 m box");

    for _ in 0..300 {
        world.step(DT);
    }

    assert!(
        world.linear_velocity(box_id).length() <= 0.05,
        "box did not settle on height grid"
    );

    let xf = world.transform(box_id);
    let bottom_corners = [
        Vec3::new(-0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, -0.5),
        Vec3::new(0.5, -0.5, 0.5),
        Vec3::new(-0.5, -0.5, 0.5),
    ];

    for (idx, local_corner) in bottom_corners.iter().enumerate() {
        let world_corner = xf.apply(*local_corner);
        let grid_h = grid.base_height(world_corner.x, world_corner.z);
        let diff = abs_f(world_corner.y - grid_h);
        assert!(
            diff <= LINEAR_SLOP,
            "corner {idx} at ({}, {}) has y={} vs grid height {grid_h} (diff={diff} > {LINEAR_SLOP})",
            world_corner.x,
            world_corner.z,
            world_corner.y
        );
    }
}
