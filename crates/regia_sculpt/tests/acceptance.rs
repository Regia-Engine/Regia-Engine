// SPDX-License-Identifier: MPL-2.0
//! Sculpt acceptance criteria, including the production-size replay fixture.

use regia_sculpt::{Brush, BrushKind, DetailSize, Mesh, Sample, Sculpt, Symmetry};

fn sample(x: f32) -> Sample {
    Sample {
        center: [x, 0.0, 1.0],
        normal: [0.0, 0.0, 1.0],
        pressure: 1.0,
        delta: [0.01, 0.0, 0.0],
        world_per_pixel: 0.01,
    }
}

#[test]
fn explicit_strokes_replay_bit_identically_on_500k_triangles() {
    let mesh = Mesh::uv_sphere(500, 501, 1.0).expect("sphere");
    assert_eq!(mesh.triangles.len(), 500_000);
    let mut a = Sculpt::new(mesh.clone()).expect("session");
    let mut b = Sculpt::new(mesh).expect("session");
    let initial = a.hash();
    let brush = Brush {
        radius: 0.08,
        strength: 0.2,
        spacing: 0.1,
        ..Brush::default()
    };
    let samples: Vec<_> = (0..200).map(|i| sample(-0.4 + i as f32 * 0.004)).collect();
    let recorded = serde_json::to_vec(&(brush.clone(), &samples)).expect("record explicit input");
    let replay: (Brush, Vec<Sample>) = serde_json::from_slice(&recorded).expect("read explicit input");
    for (sculpt, (brush, samples)) in [(&mut a, (brush, samples)), (&mut b, replay)] {
        sculpt.begin(brush).expect("begin");
        for sample in samples {
            sculpt.stroke(sample).expect("stroke");
        }
        sculpt.end().expect("end");
    }
    assert_ne!(a.hash(), initial);
    assert_eq!(a.hash(), b.hash());
    assert_eq!(a.mesh(), b.mesh());
    let stroked = a.hash();
    let remesh = a.remesh(0.08).expect("remesh stroked 500k mesh");
    assert!((remesh.output_volume / remesh.input_volume - 1.0).abs() <= 0.02);
    assert!(a.mesh().is_closed());
    a.undo().expect("undo remesh");
    assert_eq!(a.hash(), stroked);
    a.undo().expect("undo");
    assert_eq!(a.hash(), initial);
}

#[test]
fn dyntopo_enforces_edge_length_band() {
    let mut sculpt = Sculpt::new(Mesh::uv_sphere(16, 17, 1.0).expect("sphere")).expect("session");
    sculpt
        .begin(Brush {
            radius: 3.0,
            strength: 0.0,
            detail: Some(DetailSize::World(0.25)),
            ..Brush::default()
        })
        .expect("begin");
    let report = sculpt.stroke(sample(0.0)).expect("stroke");
    sculpt.end().expect("end");
    assert!(report.split_edges > 0);
    assert!(report.collapsed_edges > 0);
    let (min, max) = sculpt.mesh().edge_bounds();
    assert!(min >= 0.25 * 0.3, "min {min}");
    assert!(max <= 0.25 * 1.01, "max {max}");
    assert!(sculpt.mesh().is_closed());
}

#[test]
fn multires_round_trip_retains_fine_displacement_and_moves_coarse_surface() {
    let mut sculpt = Sculpt::new(Mesh::uv_sphere(16, 17, 1.0).expect("sphere")).expect("session");
    sculpt.subdivide().expect("subdivide");
    sculpt
        .begin(Brush {
            radius: 0.4,
            ..Brush::default()
        })
        .expect("begin");
    sculpt.stroke(sample(0.0)).expect("stroke");
    sculpt.end().expect("end");
    let fine = sculpt.hash();
    sculpt.set_level(0).expect("coarse");
    sculpt.set_level(1).expect("fine");
    assert_eq!(sculpt.hash(), fine);
    sculpt.set_level(0).expect("coarse");
    sculpt
        .begin(Brush {
            kind: BrushKind::Grab,
            radius: 3.0,
            symmetry: Symmetry::default(),
            ..Brush::default()
        })
        .expect("begin");
    sculpt.stroke(sample(0.0)).expect("stroke");
    sculpt.end().expect("end");
    sculpt.set_level(1).expect("fine");
    assert_ne!(sculpt.hash(), fine);
}

#[test]
fn voxel_remesh_preserves_closed_sphere_volume_within_two_percent() {
    let mesh = Mesh::uv_sphere(64, 65, 1.0).expect("sphere");
    let before = mesh.volume();
    let mut sculpt = Sculpt::new(mesh).expect("session");
    let report = sculpt.remesh(0.08).expect("remesh");
    assert!(report.grid_points > 0);
    assert!(sculpt.mesh().is_closed());
    assert!((sculpt.mesh().volume() / before - 1.0).abs() <= 0.02);
}
