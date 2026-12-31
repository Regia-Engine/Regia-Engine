// SPDX-License-Identifier: MPL-2.0
//! Narrowphase benchmark (Acceptance 8, ADR-14294):
//! 2,000 unit boxes resting on a ~100,000-triangle mesh and on a height grid of the same
//! resolution. Run in release mode and record the output in `docs/perf-log.md`:
//!
//! `cargo test --release -p regia_phys_core --test mesh_contact_bench -- --ignored --nocapture`

use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

use regia_phys_core::constants::MESH_REST_OFFSET;
use regia_phys_core::contact::sim::{CollideSettings, ContactBody, ContactShape, ContactSim};
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::mesh::{Mesh, MeshData};
use regia_phys_core::geom::tri_source::HeightField;
use regia_phys_core::narrow::vec_math::{Quaternion, Transform, Vec3};
use regia_phys_core::{Material, Shape};

fn static_body() -> ContactBody {
    ContactBody {
        transform: Transform::IDENTITY,
        center: Vec3::ZERO,
        local_center: Vec3::ZERO,
        max_extent: Vec3::ZERO,
        is_static: true,
        is_fast: false,
    }
}

fn dynamic_box_body(p: Vec3) -> ContactBody {
    ContactBody {
        transform: Transform {
            p,
            q: Quaternion::IDENTITY,
        },
        center: p,
        local_center: Vec3::ZERO,
        max_extent: Vec3::new(0.5, 0.5, 0.5),
        is_static: false,
        is_fast: false,
    }
}

#[allow(clippy::disallowed_methods)]
fn bench_surface(label: &str, surface: &Shape) {
    let box_shape = Shape::cuboid(0.5, 0.5, 0.5);
    let side_a = ContactShape {
        shape: surface,
        material: Material::default(),
        enable_hit_events: false,
    };
    let side_b = ContactShape {
        shape: &box_shape,
        material: Material::default(),
        enable_hit_events: false,
    };
    let body_a = static_body();

    // 40 x 50 = 2,000 boxes spaced across the 224 m x 224 m surface.
    let mut bodies = Vec::with_capacity(2000);
    for ix in 0..40 {
        for iz in 0..50 {
            let x = -100.0 + 5.0 * ix as f32 + 0.13;
            let z = -100.0 + 4.0 * iz as f32 + 0.27;
            bodies.push(dynamic_box_body(Vec3::new(x, 0.5 + MESH_REST_OFFSET, z)));
        }
    }

    // 1) Cold first collide (populates triangle cache + SAT cache).
    let mut contacts: Vec<ContactSim> = vec![ContactSim::new(true, true); bodies.len()];
    let no_recycle = CollideSettings {
        recycle_distance: 0.0,
        defer_recycled_update: false,
    };
    let t_cold = Instant::now();
    let mut cold_points = 0usize;
    for (c, b) in contacts.iter_mut().zip(&bodies) {
        c.collide(side_a, &body_a, side_b, b, true, &no_recycle);
        cold_points += c.manifolds().iter().map(|m| m.point_count).sum::<usize>();
    }
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    black_box(cold_points);

    // 2) Warm narrowphase (recycling disabled so every step runs triangle SAT with warm caches).
    let iters = 20usize;
    let t_warm = Instant::now();
    let mut warm_points = 0usize;
    for _ in 0..iters {
        for (c, b) in contacts.iter_mut().zip(&bodies) {
            c.collide(side_a, &body_a, side_b, b, true, &no_recycle);
            warm_points += c.manifolds().iter().map(|m| m.point_count).sum::<usize>();
        }
    }
    let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    black_box(warm_points);

    // 3) Recycled steady-state narrowphase (default settings, resting boxes).
    let recycle_settings = CollideSettings::default();
    let t_rec = Instant::now();
    let mut rec_points = 0usize;
    for _ in 0..iters {
        for (c, b) in contacts.iter_mut().zip(&bodies) {
            c.collide(side_a, &body_a, side_b, b, true, &recycle_settings);
            rec_points += c.manifolds().iter().map(|m| m.point_count).sum::<usize>();
        }
    }
    let rec_ms = t_rec.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    black_box(rec_points);

    println!(
        "{label}: cold={cold_ms:.3} ms ({cold_points} pts), warm_sat={warm_ms:.3} ms/step, recycled={rec_ms:.3} ms/step"
    );
}

#[test]
#[ignore = "bench: run in release with --ignored --nocapture"]
fn bench_2000_boxes_on_100k_triangles() {
    // 224 x 224 cells = 100,352 triangles.
    let mesh_data = MeshData::create_grid(224, 224, 1.0, 1, true).expect("100k tri mesh");
    let mesh = Shape::mesh(Mesh::from_data(Arc::new(mesh_data)));

    let cols = 225usize;
    let rows = 225usize;
    let frame = GridFrame {
        origin: [-112.0, -112.0],
        spacing: 1.0,
        height_scale: regia_phys_core::geom::height::Scale::IDENTITY,
        ..GridFrame::default()
    };
    let grid = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::Rising),
        cols,
        rows,
        vec![0.0; cols * rows],
    )
    .expect("100k tri height grid");
    let hf = Shape::height_field(HeightField::from_grid(grid).expect("triangle grid"));

    bench_surface("mesh_100352_tris_2000_boxes", &mesh);
    bench_surface("height_grid_100352_tris_2000_boxes", &hf);
}
