// SPDX-License-Identifier: MPL-2.0
//! Topology, hierarchy and remesh edge cases without golden images.

use regia_sculpt::{Brush, BrushKind, DetailSize, Mesh, Sample, Sculpt};

fn sample() -> Sample {
    Sample {
        center: [0.0, 0.0, 1.0],
        normal: [0.0, 0.0, 1.0],
        pressure: 1.0,
        delta: [0.01, 0.0, 0.0],
        world_per_pixel: 0.025,
    }
}
fn sphere() -> Mesh {
    Mesh::uv_sphere(16, 17, 1.0).expect("sphere")
}

#[test]
fn screen_detail_matches_equivalent_world_detail_and_undo_restores_topology() {
    let mut hashes = Vec::new();
    for detail in [DetailSize::World(0.25), DetailSize::Screen(10.0)] {
        let mut sculpt = Sculpt::new(sphere()).expect("session");
        let before = sculpt.hash();
        sculpt
            .begin(Brush {
                radius: 3.0,
                strength: 0.0,
                detail: Some(detail),
                ..Brush::default()
            })
            .expect("begin");
        sculpt.stroke(sample()).expect("stroke");
        sculpt.end().expect("end");
        assert!(sculpt.mesh().is_closed());
        hashes.push(sculpt.hash());
        sculpt.undo().expect("undo");
        assert_eq!(sculpt.hash(), before);
        assert_eq!(sculpt.mesh(), &sphere());
    }
    assert_eq!(hashes[0], hashes[1]);
}

#[test]
fn multiple_dyntopo_stamps_restore_original_storage_lengths() {
    for cancel in [true, false] {
        let mut sculpt = Sculpt::new(sphere()).expect("session");
        let before = sculpt.hash();
        sculpt
            .begin(Brush {
                radius: 1.2,
                strength: 1.0,
                detail: Some(DetailSize::World(0.16)),
                ..Brush::default()
            })
            .expect("begin");
        for i in 0..6 {
            let mut input = sample();
            input.center[0] = i as f32 * 0.1;
            sculpt.stroke(input).expect("adaptive stamp");
        }
        assert_ne!(sculpt.mesh().triangles.len(), sphere().triangles.len());
        if cancel {
            sculpt.cancel().expect("cancel");
        } else {
            sculpt.end().expect("end");
            sculpt.undo().expect("undo");
        }
        assert_eq!(sculpt.hash(), before);
        assert_eq!(sculpt.mesh(), &sphere());
    }
}

#[test]
fn multires_details_and_masks_propagate_and_undo_from_another_selected_level() {
    let mut sculpt = Sculpt::new(sphere()).expect("session");
    sculpt.subdivide().expect("level1");
    sculpt.subdivide().expect("level2");
    sculpt
        .begin(Brush {
            radius: 0.3,
            ..Brush::default()
        })
        .expect("begin");
    sculpt.stroke(sample()).expect("stroke");
    sculpt.end().expect("end");
    assert!(
        sculpt
            .displacement(2)
            .expect("details")
            .iter()
            .flatten()
            .any(|&x| x != 0.0)
    );
    let fine = sculpt.hash();
    for _ in 0..5 {
        sculpt.set_level(0).expect("base");
        sculpt.set_level(2).expect("fine");
        assert_eq!(sculpt.hash(), fine);
    }
    sculpt.set_level(0).expect("base");
    sculpt
        .begin(Brush {
            kind: BrushKind::Mask,
            radius: 0.4,
            ..Brush::default()
        })
        .expect("begin mask");
    sculpt.stroke(sample()).expect("mask");
    sculpt.end().expect("end mask");
    sculpt.set_level(2).expect("fine");
    assert!(sculpt.masks().iter().any(|&m| m > 0.0));
    sculpt.undo().expect("undo base from fine");
    sculpt.set_level(2).expect("fine");
    assert_eq!(sculpt.hash(), fine);
    sculpt.set_level(0).expect("base");
    assert!(
        sculpt
            .begin(Brush {
                detail: Some(DetailSize::World(0.1)),
                ..Brush::default()
            })
            .is_err()
    );
}

#[test]
fn a_middle_level_edit_propagates_both_directions_and_undo_restores_every_level() {
    let mut sculpt = Sculpt::new(sphere()).expect("sphere");
    sculpt.subdivide().expect("middle");
    sculpt.subdivide().expect("fine");
    let mut before = Vec::new();
    for level in 0..3 {
        sculpt.set_level(level).expect("level");
        before.push(sculpt.hash());
    }
    sculpt.set_level(1).expect("middle");
    sculpt
        .begin(Brush {
            radius: 0.5,
            ..Brush::default()
        })
        .expect("begin");
    sculpt.stroke(sample()).expect("middle stroke");
    sculpt.end().expect("end");
    for (level, hash) in before.iter().enumerate() {
        sculpt.set_level(level).expect("level");
        assert_ne!(&sculpt.hash(), hash);
    }
    sculpt.undo().expect("undo from fine");
    for (level, hash) in before.iter().enumerate() {
        sculpt.set_level(level).expect("level");
        assert_eq!(&sculpt.hash(), hash);
    }
}

#[test]
fn multires_rejects_a_fine_edit_that_degenerates_the_coarse_surface() {
    let mesh = Mesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        triangles: vec![[0, 1, 2]],
    };
    let mut sculpt = Sculpt::new(mesh.clone()).expect("triangle");
    sculpt.subdivide().expect("fine");
    let initial = sculpt.hash();
    sculpt
        .begin(Brush {
            kind: BrushKind::Grab,
            radius: 0.1,
            strength: 1.0,
            ..Brush::default()
        })
        .expect("begin");
    sculpt
        .stroke(Sample {
            center: [0.0, 1.0, 0.0],
            delta: [2.0, -1.0, 0.0],
            ..sample()
        })
        .expect("valid fine edit");
    sculpt.mesh().validate().expect("fine triangles remain valid");
    let before_end = sculpt.hash();
    assert_eq!(
        sculpt.end().expect_err("coarse degeneracy").code(),
        "sculpt_topology"
    );
    assert!(sculpt.stroke_active());
    assert_eq!(sculpt.hash(), before_end);
    sculpt.cancel().expect("cancel rejected edit");
    assert_eq!(sculpt.hash(), initial);
    sculpt.set_level(0).expect("base");
    assert_eq!(sculpt.mesh(), &mesh);
}

#[test]
fn subdivision_rejects_unrepresentable_child_triangles_without_mutation() {
    let mut sculpt = Sculpt::new(Mesh {
        positions: vec![[0.0, 0.0, 0.0], [1.5e-6, 0.0, 0.0], [0.0, 1.5e-6, 0.0]],
        triangles: vec![[0, 1, 2]],
    })
    .expect("small valid triangle");
    let before = sculpt.stats();
    assert!(sculpt.subdivide().is_err());
    assert_eq!(sculpt.stats(), before);
}

#[test]
fn remesh_a_deformed_surface_preserves_volume_and_can_restore_hierarchy() {
    let mut sculpt = Sculpt::new(sphere()).expect("session");
    sculpt.subdivide().expect("level");
    sculpt
        .begin(Brush {
            radius: 0.5,
            ..Brush::default()
        })
        .expect("begin");
    for _ in 0..10 {
        sculpt.stroke(sample()).expect("stroke");
    }
    sculpt.end().expect("end");
    let before = sculpt.hash();
    let volume = sculpt.mesh().volume();
    let report = sculpt.remesh(0.1).expect("remesh");
    assert_eq!(sculpt.stats().levels, 1);
    assert!(sculpt.mesh().is_closed());
    assert!((report.output_volume / volume - 1.0).abs() < 0.02);
    sculpt.undo().expect("undo");
    assert_eq!(sculpt.hash(), before);
    assert_eq!(sculpt.stats().levels, 2);
}

#[test]
fn open_mesh_remesh_is_rejected_without_erasing_the_surface() {
    let mut mesh = sphere();
    mesh.triangles.pop();
    let mut sculpt = Sculpt::new(mesh).expect("open sculpt input");
    let before = sculpt.hash();
    assert_eq!(
        sculpt.remesh(0.1).expect_err("open remesh").code(),
        "sculpt_topology"
    );
    assert_eq!(sculpt.hash(), before);
}

#[test]
fn remesh_translated_and_reversed_orientation_spheres() {
    for reverse in [false, true] {
        let mut mesh = sphere();
        for p in &mut mesh.positions {
            p[0] += 7.3;
            p[1] -= 2.1;
        }
        if reverse {
            for t in &mut mesh.triangles {
                t.swap(1, 2);
            }
        }
        let volume = mesh.volume();
        let mut sculpt = Sculpt::new(mesh).expect("mesh");
        sculpt.remesh(0.12).expect("remesh");
        assert!(sculpt.mesh().is_closed());
        assert!((sculpt.mesh().volume() / volume - 1.0).abs() <= 0.02);
    }
}

#[test]
fn remesh_preserves_a_torus_hole_and_volume() {
    let (around, tube) = (48_u32, 24_u32);
    let mut mesh = Mesh {
        positions: Vec::new(),
        triangles: Vec::new(),
    };
    for i in 0..around {
        let a = std::f32::consts::TAU * i as f32 / around as f32;
        for j in 0..tube {
            let b = std::f32::consts::TAU * j as f32 / tube as f32;
            let radius = 1.0 + 0.35 * b.cos();
            mesh.positions
                .push([radius * a.cos(), 0.35 * b.sin(), radius * a.sin()]);
        }
    }
    for i in 0..around {
        for j in 0..tube {
            let a = i * tube + j;
            let b = ((i + 1) % around) * tube + j;
            let c = i * tube + (j + 1) % tube;
            let d = ((i + 1) % around) * tube + (j + 1) % tube;
            mesh.triangles.extend([[a, b, c], [b, d, c]]);
        }
    }
    let volume = mesh.volume();
    assert!(mesh.is_closed());
    let mut sculpt = Sculpt::new(mesh).expect("torus");
    sculpt.remesh(0.09).expect("torus remesh");
    assert!(sculpt.mesh().is_closed());
    assert!((sculpt.mesh().volume() / volume - 1.0).abs() <= 0.02);
    assert!(sculpt.query_faces([0.0; 3], 0.5).expect("hole").is_empty());
}

#[test]
fn remesh_retains_an_enclosed_cavity() {
    let mut mesh = Mesh::uv_sphere(32, 33, 1.0).expect("outer");
    let inner = Mesh::uv_sphere(24, 25, 0.5).expect("inner");
    let offset = mesh.positions.len() as u32;
    mesh.positions.extend(inner.positions);
    mesh.triangles.extend(
        inner
            .triangles
            .into_iter()
            .map(|[a, b, c]| [a + offset, c + offset, b + offset]),
    );
    let volume = mesh.volume();
    assert!(mesh.is_closed());
    let mut sculpt = Sculpt::new(mesh).expect("cavity");
    sculpt.remesh(0.09).expect("cavity remesh");
    assert!(sculpt.mesh().is_closed());
    assert!((sculpt.mesh().volume() / volume - 1.0).abs() <= 0.02);
    assert!(
        sculpt
            .query_faces([0.0; 3], 0.35)
            .expect("empty center")
            .is_empty()
    );
    assert!(!sculpt.query_faces([0.0; 3], 0.6).expect("inner wall").is_empty());
}
