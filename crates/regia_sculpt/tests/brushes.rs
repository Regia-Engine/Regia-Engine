// SPDX-License-Identifier: MPL-2.0
//! Brush behavior, bounded inputs, BVH refits and undo properties.

use regia_sculpt::{Brush, BrushKind, Falloff, Mesh, Sample, Sculpt, Symmetry};

fn input() -> Sample {
    Sample {
        center: [0.0, 0.0, 1.0],
        normal: [0.0, 0.0, 1.0],
        pressure: 1.0,
        delta: [0.1, 0.0, 0.0],
        world_per_pixel: 0.01,
    }
}

fn sphere() -> Sculpt {
    Sculpt::new(Mesh::uv_sphere(24, 25, 1.0).expect("sphere")).expect("session")
}

#[test]
fn every_brush_changes_its_channel_and_undo_restores_exact_bytes() {
    for kind in [
        BrushKind::Draw,
        BrushKind::ClayStrips,
        BrushKind::Inflate,
        BrushKind::Smooth,
        BrushKind::Flatten,
        BrushKind::Pinch,
        BrushKind::Crease,
        BrushKind::Grab,
        BrushKind::SnakeHook,
        BrushKind::Mask,
    ] {
        let mut sculpt = sphere();
        let hash = sculpt.hash();
        let positions = sculpt.mesh().positions.clone();
        sculpt
            .begin(Brush {
                kind,
                radius: 0.6,
                ..Brush::default()
            })
            .expect("begin");
        let report = sculpt.stroke(input()).expect("stroke");
        assert!(report.changed_vertices > 0, "{kind:?}");
        assert_ne!(sculpt.hash(), hash, "{kind:?}");
        assert!(sculpt.stats().changed_nodes > 0);
        if kind == BrushKind::Mask {
            assert_eq!(sculpt.mesh().positions, positions);
        }
        sculpt.end().expect("end");
        sculpt.undo().expect("undo");
        assert_eq!(sculpt.hash(), hash, "{kind:?}");
    }
}

#[test]
fn grab_retains_its_selection_while_snake_hook_selects_at_each_sample() {
    let mesh = Mesh {
        positions: vec![
            [-1.0, 0.0, 0.0],
            [-1.1, 0.1, 0.0],
            [-0.9, 0.1, 0.0],
            [1.0, 0.0, 0.0],
            [0.9, 0.1, 0.0],
            [1.1, 0.1, 0.0],
        ],
        triangles: vec![[0, 1, 2], [3, 4, 5]],
    };
    for kind in [BrushKind::Grab, BrushKind::SnakeHook] {
        let mut sculpt = Sculpt::new(mesh.clone()).expect("two patches");
        sculpt
            .begin(Brush {
                kind,
                radius: 0.4,
                strength: 1.0,
                falloff: Falloff::Constant,
                ..Brush::default()
            })
            .expect("begin");
        sculpt
            .stroke(Sample {
                center: [-1.0, 0.0, 0.0],
                delta: [0.0; 3],
                ..input()
            })
            .expect("pick");
        sculpt
            .stroke(Sample {
                center: [1.0, 0.0, 0.0],
                delta: [0.0, 0.0, 0.1],
                ..input()
            })
            .expect("move");
        let left = &sculpt.mesh().positions[..3];
        let right = &sculpt.mesh().positions[3..];
        if kind == BrushKind::Grab {
            assert!(left.iter().all(|p| p[2] == 0.1));
            assert_eq!(right, &mesh.positions[3..]);
        } else {
            assert_eq!(left, &mesh.positions[..3]);
            assert!(right.iter().all(|p| p[2] == 0.1));
        }
    }
}

#[test]
fn masks_block_deformation_and_negative_mask_erases() {
    let mut sculpt = sphere();
    let brush = Brush {
        kind: BrushKind::Mask,
        radius: 0.6,
        strength: 1.0,
        falloff: Falloff::Constant,
        ..Brush::default()
    };
    sculpt.begin(brush.clone()).expect("begin");
    sculpt.stroke(input()).expect("mask");
    sculpt.end().expect("end");
    let protected = sculpt.hash();
    sculpt
        .begin(Brush {
            kind: BrushKind::Draw,
            ..brush.clone()
        })
        .expect("begin");
    sculpt.stroke(input()).expect("draw");
    sculpt.end().expect("end");
    assert_eq!(protected, sculpt.hash());
    sculpt
        .begin(Brush {
            strength: -1.0,
            ..brush
        })
        .expect("begin");
    sculpt.stroke(input()).expect("erase");
    sculpt.end().expect("end");
    assert!(sculpt.masks().iter().all(|&m| m == 0.0));
}

#[test]
fn symmetry_has_all_reflections_without_double_stamping_the_seams() {
    let mut base = sphere();
    let mut reflected = sphere();
    let brush = Brush {
        radius: 0.4,
        ..Brush::default()
    };
    base.begin(brush.clone()).expect("begin");
    base.stroke(input()).expect("stroke");
    reflected
        .begin(Brush {
            symmetry: Symmetry {
                x: true,
                y: false,
                z: false,
            },
            ..brush
        })
        .expect("begin");
    reflected.stroke(input()).expect("stroke");
    assert_eq!(base.hash(), reflected.hash());
    let mut all = sphere();
    all.begin(Brush {
        radius: 0.25,
        symmetry: Symmetry {
            x: true,
            y: true,
            z: true,
        },
        ..Brush::default()
    })
    .expect("begin");
    let mut sample = input();
    sample.center = [0.577, 0.577, 0.577];
    sample.normal = sample.center;
    all.stroke(sample).expect("stroke");
    let original = sphere();
    for signs in [
        [1.0, 1.0, 1.0],
        [-1.0, 1.0, 1.0],
        [1.0, -1.0, 1.0],
        [1.0, 1.0, -1.0],
        [-1.0, -1.0, -1.0],
    ] {
        let center = std::array::from_fn(|i| sample.center[i] * signs[i]);
        assert!(
            all.query_vertices(center, 0.25)
                .expect("query")
                .into_iter()
                .any(|i| all.mesh().positions[i as usize] != original.mesh().positions[i as usize])
        );
    }
}

#[test]
fn mirrored_normal_components_cancel_at_the_symmetry_plane() {
    let mesh = Mesh {
        positions: vec![
            [0.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, -1.0, 0.0],
        ],
        triangles: vec![[0, 2, 3], [0, 3, 1], [0, 1, 4], [0, 4, 2]],
    };
    let mut sculpt = Sculpt::new(mesh).expect("mesh");
    sculpt
        .begin(Brush {
            radius: 3.0,
            symmetry: Symmetry {
                x: true,
                ..Symmetry::default()
            },
            ..Brush::default()
        })
        .expect("begin");
    sculpt
        .stroke(Sample {
            center: [0.0; 3],
            normal: [1.0, 0.0, 1.0],
            ..input()
        })
        .expect("stroke");
    assert_eq!(sculpt.mesh().positions[0][0], 0.0);
    assert!(sculpt.mesh().positions[0][2] > 0.0);
    assert_eq!(sculpt.mesh().positions[1][0], -sculpt.mesh().positions[2][0]);
}

#[test]
fn bvh_vertex_queries_match_exhaustive_search_after_deformation_and_undo() {
    let mut sculpt = sphere();
    sculpt
        .begin(Brush {
            kind: BrushKind::Grab,
            radius: 0.8,
            ..Brush::default()
        })
        .expect("begin");
    for _ in 0..10 {
        sculpt.stroke(input()).expect("stroke");
    }
    sculpt.end().expect("end");
    for phase in 0..2 {
        for x in -5..=5 {
            let center = [x as f32 * 0.2, 0.0, 1.0];
            let radius = 0.3;
            let expected: Vec<_> = sculpt
                .mesh()
                .positions
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.iter().zip(center).map(|(a, b)| (a - b) * (a - b)).sum::<f32>() <= radius * radius
                })
                .map(|(i, _)| i as u32)
                .collect();
            assert_eq!(
                sculpt.query_vertices(center, radius).expect("query"),
                expected,
                "phase {phase}"
            );
        }
        if phase == 0 {
            sculpt.undo().expect("undo");
        }
    }
}

#[test]
fn spacing_resamples_segments_and_rejects_excess_work_atomically() {
    let mut sculpt = sphere();
    sculpt
        .begin(Brush {
            radius: 0.2,
            spacing: 0.5,
            ..Brush::default()
        })
        .expect("begin");
    assert_eq!(sculpt.stroke(input()).expect("initial").stamps, 1);
    let mut sample = input();
    sample.center[0] = 0.05;
    assert_eq!(sculpt.stroke(sample).expect("short").stamps, 0);
    sample.center[0] = 0.25;
    assert_eq!(sculpt.stroke(sample).expect("long").stamps, 2);
    let before = sculpt.hash();
    sample.center[0] = 1000.0;
    assert_eq!(sculpt.stroke(sample).expect_err("budget").code(), "sculpt_limit");
    assert_eq!(sculpt.hash(), before);
    sculpt.cancel().expect("cancel");
    assert_eq!(sculpt.hash(), sphere().hash());
}

#[test]
fn spaced_grab_carries_motion_across_samples_without_a_stamp() {
    let mut sculpt = sphere();
    let original = sculpt.mesh().positions.clone();
    sculpt
        .begin(Brush {
            kind: BrushKind::Grab,
            radius: 3.0,
            strength: 1.0,
            spacing: 0.125,
            falloff: Falloff::Constant,
            ..Brush::default()
        })
        .expect("begin");
    let mut sample = input();
    sample.delta = [0.0; 3];
    sculpt.stroke(sample).expect("initial");
    for i in 1..=3 {
        sample.center[0] = i as f32 * 0.125;
        sample.delta = [0.125, 0.0, 0.0];
        let result = sculpt.stroke(sample).expect("motion");
        assert_eq!(result.stamps, usize::from(i == 3));
    }
    for (before, after) in original.iter().zip(&sculpt.mesh().positions) {
        assert_eq!(after[0], before[0] + 0.375);
    }
}

#[test]
fn bad_numbers_and_wrong_state_are_errors_without_mutation() {
    let mut sculpt = sphere();
    let hash = sculpt.hash();
    assert!(sculpt.stroke(input()).is_err());
    assert!(
        sculpt
            .begin(Brush {
                radius: f32::NAN,
                ..Brush::default()
            })
            .is_err()
    );
    assert!(
        sculpt
            .begin(Brush {
                strength: 2.0,
                ..Brush::default()
            })
            .is_err()
    );
    sculpt.begin(Brush::default()).expect("begin");
    assert!(sculpt.begin(Brush::default()).is_err());
    assert!(sculpt.remesh(0.1).is_err());
    assert!(sculpt.subdivide().is_err());
    let mut bad = input();
    bad.pressure = f32::INFINITY;
    assert!(sculpt.stroke(bad).is_err());
    assert_eq!(sculpt.hash(), hash);
    sculpt.cancel().expect("cancel");
    assert!(sculpt.query_faces([f32::NAN; 3], 1.0).is_err());
    assert!(sculpt.set_level(1).is_err());
    assert!(sculpt.remesh(1e-5).is_err());
    assert_eq!(sculpt.hash(), hash);
}

#[test]
fn rejected_degenerate_stamp_rolls_back_mesh_and_active_undo_nodes() {
    let mesh = Mesh {
        positions: vec![[0.0, 0.0, 1.0], [1.0, 0.0, 1.0], [0.0, 0.0, 2.0]],
        triangles: vec![[0, 1, 2]],
    };
    let mut sculpt = Sculpt::new(mesh).expect("vertical triangle");
    let hash = sculpt.hash();
    sculpt
        .begin(Brush {
            kind: BrushKind::Flatten,
            radius: 4.0,
            strength: 1.0,
            falloff: Falloff::Constant,
            ..Brush::default()
        })
        .expect("begin");
    let error = sculpt
        .stroke(Sample {
            center: [0.0; 3],
            ..input()
        })
        .expect_err("zero area");
    assert_eq!(error.code(), "sculpt_topology");
    assert_eq!(sculpt.hash(), hash);
    assert_eq!(sculpt.stats().changed_nodes, 0);
    assert!(sculpt.stroke_active());
    sculpt.cancel().expect("cancel");
    assert_eq!(sculpt.hash(), hash);
}

#[test]
fn full_triangle_query_finds_a_face_even_without_vertices_in_the_brush() {
    let sculpt = Sculpt::new(Mesh {
        positions: vec![[-10.0, -10.0, 0.0], [10.0, -10.0, 0.0], [0.0, 10.0, 0.0]],
        triangles: vec![[0, 1, 2]],
    })
    .expect("mesh");
    assert!(sculpt.query_vertices([0.0; 3], 0.1).expect("vertices").is_empty());
    assert_eq!(sculpt.query_faces([0.0; 3], 0.1).expect("faces"), vec![0]);
}

#[test]
fn mesh_validation_rejects_invalid_indices_and_degenerate_geometry() {
    assert!(
        Sculpt::new(Mesh {
            positions: vec![[0.0; 3]; 3],
            triangles: vec![[0, 1, 2]]
        })
        .is_err()
    );
    let mut mesh = Mesh::uv_sphere(8, 9, 1.0).expect("sphere");
    mesh.triangles[0][0] = u32::MAX;
    assert!(Sculpt::new(mesh).is_err());
    assert!(Mesh::uv_sphere(u32::MAX, u32::MAX, 1.0).is_err());
}

#[test]
fn undo_history_bounds_empty_strokes_as_well_as_snapshot_payloads() {
    let mut sculpt = Sculpt::new(Mesh::uv_sphere(8, 9, 1.0).expect("sphere")).expect("session");
    let original = sculpt.hash();
    for _ in 0..300 {
        sculpt.begin(Brush::default()).expect("begin empty stroke");
        sculpt.end().expect("end empty stroke");
    }
    assert_eq!(sculpt.stats().undo_entries, 256);
    for _ in 0..256 {
        sculpt.undo().expect("retained transaction");
    }
    assert!(sculpt.undo().is_err());
    assert_eq!(sculpt.hash(), original);
}

/// Each mirrored half of a stamp may stay inside the coordinate limit while their blend leaves it. The stroke is
/// refused then, and the mesh stays as it was.
#[test]
fn a_symmetric_stroke_cannot_blend_a_vertex_past_the_coordinate_limit() {
    let ([x0, x1], [y0, y1], [z0, z1]) = ([10_000.0, 10_100.0], [986_000.0, 986_100.0], [0.0, 100.0]);
    let mesh = Mesh {
        positions: vec![
            [x0, y0, z0],
            [x1, y0, z0],
            [x1, y1, z0],
            [x0, y1, z0],
            [x0, y0, z1],
            [x1, y0, z1],
            [x1, y1, z1],
            [x0, y1, z1],
        ],
        triangles: vec![
            [0, 2, 1],
            [0, 3, 2],
            [4, 5, 6],
            [4, 6, 7],
            [0, 1, 5],
            [0, 5, 4],
            [2, 3, 7],
            [2, 7, 6],
            [0, 4, 7],
            [0, 7, 3],
            [1, 2, 6],
            [1, 6, 5],
        ],
    };
    let mut sculpt = Sculpt::new(mesh).expect("a valid box");
    let before = sculpt.hash();
    sculpt
        .begin(Brush {
            kind: BrushKind::Flatten,
            radius: 1e5,
            strength: 1.0,
            falloff: Falloff::Linear,
            symmetry: Symmetry {
                x: true,
                y: false,
                z: false,
            },
            ..Brush::default()
        })
        .expect("begin");
    let result = sculpt.stroke(Sample {
        center: [40_000.0, 991_000.0, 0.0],
        normal: [0.6, 0.8, 0.0],
        pressure: 1.0,
        delta: [0.0; 3],
        world_per_pixel: 0.01,
    });
    assert!(sculpt.mesh().validate().is_ok(), "the mesh left its limits");
    assert!(result.is_err());
    assert_eq!(sculpt.hash(), before);
}
