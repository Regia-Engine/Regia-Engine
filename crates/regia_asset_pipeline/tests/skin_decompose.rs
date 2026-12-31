// SPDX-License-Identifier: MPL-2.0
//! Recovery, sparsity and robustness of offline skin decomposition.
use regia_asset_pipeline::skin_decompose::{DecompositionOptions, VertexAnimation, decompose};
use regia_core::math::{Mat4, Quat, Vec3};

fn fixture(blended: bool) -> VertexAnimation {
    let mut rest_positions = Vec::new();
    let mut known = Vec::new();
    for bone in 0..4 {
        for x in -1..=1 {
            for y in -1..=1 {
                for z in -1..=1 {
                    rest_positions.push([bone as f64 * 3.0 + x as f64 * 0.4, y as f64 * 0.5, z as f64 * 0.3]);
                    known.push(vec![(bone, 1.0)]);
                }
            }
        }
    }
    if blended {
        for bone in 0..3 {
            for i in 1..=5 {
                rest_positions.push([bone as f64 * 3.0 + i as f64 * 0.5, 0.1, 0.2]);
                known.push(vec![(bone, 1.0 - i as f64 / 6.0), (bone + 1, i as f64 / 6.0)]);
            }
        }
    }
    let frames = (0..16)
        .map(|frame| {
            let t = frame as f64 / 15.0;
            rest_positions
                .iter()
                .zip(&known)
                .map(|(p, w)| {
                    let mut q = [0.0; 3];
                    for &(bone, weight) in w {
                        let a = t * (bone as f64 + 1.0) * 0.45;
                        let (s, c) = a.sin_cos();
                        let center = bone as f64 * 3.0;
                        let v = [
                            center + c * (p[0] - center) - s * p[1],
                            s * (p[0] - center) + c * p[1] + t * (bone as f64 - 1.0) * 0.4,
                            p[2] + (t * (bone as f64 + 1.0)).sin() * 0.2,
                        ];
                        for (q, v) in q.iter_mut().zip(v) {
                            *q += weight * v;
                        }
                    }
                    q
                })
                .collect()
        })
        .collect();
    VertexAnimation {
        rest_positions,
        frames,
    }
}

fn reconstructed_rmse(
    input: &VertexAnimation,
    result: &regia_asset_pipeline::skin_decompose::Decomposition,
) -> f64 {
    let mut error = 0.0;
    for (frame, pose) in input.frames.iter().zip(&result.poses) {
        for ((rest, target), weights) in input.rest_positions.iter().zip(frame).zip(&result.weights) {
            let mut p = Vec3::ZERO;
            for w in weights {
                let bone = w.bone as usize;
                let transform = &pose[bone];
                let matrix = Mat4::from_scale_rotation_translation(
                    transform.scale,
                    transform.rotation,
                    transform.translation,
                ) * result.skeleton.inverse_bind_matrices[bone];
                p += matrix.transform_point3(Vec3::new(rest[0] as f32, rest[1] as f32, rest[2] as f32))
                    * w.weight as f32;
            }
            error += (f64::from(p.x) - target[0]).powi(2)
                + (f64::from(p.y) - target[1]).powi(2)
                + (f64::from(p.z) - target[2]).powi(2);
        }
    }
    (error / (input.frames.len() * input.rest_positions.len()) as f64).sqrt()
}

#[test]
fn synthetic_four_bone_recovery() {
    for blended in [false, true] {
        let input = fixture(blended);
        let out = decompose(
            &input,
            DecompositionOptions {
                bone_count: 4,
                iterations: 100,
                max_influences: 4,
            },
        )
        .expect("decompose known animation");
        out.skeleton.validate().expect("runtime skeleton");
        assert_eq!(out.skeleton.len(), 4);
        let rmse = reconstructed_rmse(&input, &out);
        eprintln!(
            "blended={blended} RMSE={rmse:e} extent={} normalized={:e}",
            out.stats.mesh_extent,
            rmse / out.stats.mesh_extent
        );
        assert!(
            rmse / out.stats.mesh_extent < 1e-3,
            "RMSE {rmse}, stats {:?}",
            out.stats
        );
        assert!((rmse - out.stats.rmse).abs() < 1e-5 * out.stats.mesh_extent);
    }
}

#[test]
fn repeatable_and_sparse_convex_weights() {
    let input = fixture(true);
    for max_influences in [1, 2, 4] {
        let options = DecompositionOptions {
            bone_count: 4,
            iterations: 10,
            max_influences,
        };
        let a = decompose(&input, options).expect("first");
        let b = decompose(&input, options).expect("repeat");
        assert_eq!(a, b);
        for weights in a.weights {
            assert!(!weights.is_empty() && weights.len() <= max_influences);
            assert!((weights.iter().map(|w| w.weight).sum::<f64>() - 1.0).abs() < 1e-12);
            assert!(weights.iter().all(|w| w.weight > 0.0 && (w.bone as usize) < 4));
            assert!(weights.windows(2).all(|p| p[0].bone < p[1].bone));
        }
        for pose in a.poses {
            for b in pose {
                assert!((b.rotation.length() - Quat::IDENTITY.length()).abs() < 1e-5);
            }
        }
    }
}

#[test]
fn malformed_input_is_rejected() {
    let options = DecompositionOptions {
        bone_count: 4,
        ..Default::default()
    };
    let mut input = fixture(false);
    input.frames[0].pop();
    assert!(decompose(&input, options).is_err());
    let mut input = fixture(false);
    input.rest_positions[0][0] = f64::NAN;
    assert!(decompose(&input, options).is_err());
    assert!(
        decompose(
            &fixture(false),
            DecompositionOptions {
                bone_count: 0,
                ..options
            }
        )
        .is_err()
    );
    assert!(
        decompose(
            &fixture(false),
            DecompositionOptions {
                max_influences: 0,
                ..options
            }
        )
        .is_err()
    );
}

#[test]
fn rigid_planar_and_coincident_caches_are_finite() {
    for rest_positions in [
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        vec![[2.0, -3.0, 4.0]; 6],
        vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]],
    ] {
        let frames = vec![
            rest_positions.clone(),
            rest_positions
                .iter()
                .map(|p| [p[0] + 1.0, p[1] - 2.0, p[2] + 3.0])
                .collect(),
        ];
        let input = VertexAnimation {
            rest_positions,
            frames,
        };
        let out = decompose(
            &input,
            DecompositionOptions {
                bone_count: 1,
                iterations: 2,
                max_influences: 1,
            },
        )
        .expect("degenerate rigid fit");
        assert!(reconstructed_rmse(&input, &out) < 1e-5);
        assert!(out.stats.normalized_rmse.is_finite());
    }
}

#[test]
fn callback_cancels_without_publishing_a_partial_fit() {
    use regia_asset_pipeline::skin_decompose::{DecompositionError, decompose_with_progress};
    let mut visited = Vec::new();
    let result = decompose_with_progress(&fixture(false), DecompositionOptions::default(), |done, total| {
        visited.push((done, total));
        done < 2
    });
    assert!(matches!(result, Err(DecompositionError::Cancelled)));
    assert_eq!(visited, [(0, 30), (1, 30), (2, 30)]);
}

#[test]
fn options_and_work_are_bounded_before_fitting() {
    use regia_asset_pipeline::skin_decompose::{DecompositionError, validate};
    let input = fixture(false);
    for options in [
        DecompositionOptions {
            bone_count: 65,
            ..Default::default()
        },
        DecompositionOptions {
            iterations: 0,
            ..Default::default()
        },
        DecompositionOptions {
            iterations: 1001,
            ..Default::default()
        },
        DecompositionOptions {
            max_influences: 9,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            validate(&input, options),
            Err(DecompositionError::InvalidInput(_))
        ));
    }
    let large = VertexAnimation {
        rest_positions: vec![[0.0; 3]; 6000],
        frames: vec![vec![[0.0; 3]; 6000]; 200],
    };
    assert!(matches!(
        validate(&large, DecompositionOptions::default()),
        Err(DecompositionError::Limit(_))
    ));
    assert!(matches!(
        validate(
            &input,
            DecompositionOptions {
                bone_count: 36,
                iterations: 1000,
                ..Default::default()
            }
        ),
        Err(DecompositionError::Limit(_))
    ));
}

#[test]
fn arbitrary_axis_rigid_motion_uses_runtime_pose_conventions() {
    let rest_positions = vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 3.0]];
    let rotation = Quat::from_axis_angle(Vec3::new(1.0, 2.0, -3.0).normalize(), 2.1);
    let frames = vec![
        rest_positions
            .iter()
            .map(|p| {
                let q =
                    rotation * Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32) + Vec3::new(3.0, -2.0, 0.5);
                [f64::from(q.x), f64::from(q.y), f64::from(q.z)]
            })
            .collect(),
    ];
    let input = VertexAnimation {
        rest_positions,
        frames,
    };
    let out = decompose(
        &input,
        DecompositionOptions {
            bone_count: 1,
            iterations: 3,
            max_influences: 1,
        },
    )
    .expect("fit");
    assert!(reconstructed_rmse(&input, &out) < 1e-5);
}

#[test]
fn fitting_is_independent_of_frame_order() {
    let input = fixture(true);
    let options = DecompositionOptions {
        iterations: 20,
        ..Default::default()
    };
    let a = decompose(&input, options).expect("forward frames");
    let mut reversed = input.clone();
    reversed.frames.reverse();
    let b = decompose(&reversed, options).expect("reverse frames");
    eprintln!("20 iteration forward stats {:?}; reverse {:?}", a.stats, b.stats);
    for group in 0..4 {
        let mut means = [0.0; 4];
        for weights in &a.weights[group * 27..(group + 1) * 27] {
            for w in weights {
                means[w.bone as usize] += w.weight / 27.0;
            }
        }
        eprintln!("group {group}: {means:?}");
    }
    assert!(reconstructed_rmse(&input, &a) / a.stats.mesh_extent < 1e-3);
    assert!(reconstructed_rmse(&reversed, &b) / b.stats.mesh_extent < 1e-3);
}

#[test]
fn exact_minimum_vertex_count_can_initialize_every_requested_bone() {
    let rest_positions: Vec<_> = (0..12).map(|i| [(i / 3) as f64, (i % 3) as f64, 0.0]).collect();
    let input = VertexAnimation {
        frames: vec![rest_positions.clone()],
        rest_positions,
    };
    let out = decompose(
        &input,
        DecompositionOptions {
            bone_count: 4,
            iterations: 1,
            max_influences: 4,
        },
    )
    .expect("three seed vertices per bone");
    assert_eq!(out.skeleton.len(), 4);
    assert!(out.stats.rmse < 1e-5);
}

#[test]
fn unrepresentable_scaling_returns_measured_residual() {
    let rest_positions = vec![
        [1.0, 1.0, 1.0],
        [-1.0, -1.0, 1.0],
        [-1.0, 1.0, -1.0],
        [1.0, -1.0, -1.0],
    ];
    let frames = vec![
        rest_positions
            .iter()
            .map(|p| p.map(|coordinate| coordinate * 2.0))
            .collect(),
    ];
    let input = VertexAnimation {
        rest_positions,
        frames,
    };
    let result = decompose(
        &input,
        DecompositionOptions {
            bone_count: 1,
            iterations: 2,
            max_influences: 1,
        },
    )
    .expect("a rigid approximation still returns its error");
    let rmse = reconstructed_rmse(&input, &result);
    assert!((rmse - 3.0_f64.sqrt()).abs() < 1e-6);
    assert!((result.stats.rmse - rmse).abs() < 1e-6);
    assert!((result.stats.normalized_rmse - 0.5).abs() < 1e-6);
}
