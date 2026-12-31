// SPDX-License-Identifier: MPL-2.0
//! Bounded structured operands exercise both valid geometry and adapter refusals.
use regia_mesh_bool::{BoolOp, Mesh, boolean, boolean_many, verify_closed};

fn cube(lo: [f64; 3], hi: [f64; 3]) -> (Vec<[f64; 3]>, Vec<[u32; 3]>) {
    let positions = (0..8)
        .map(|i| std::array::from_fn(|axis| if i & (1 << axis) == 0 { lo[axis] } else { hi[axis] }))
        .collect();
    let mut triangles = Vec::new();
    for axis in 0..3 {
        let u = (axis + 1) % 3;
        let v = (axis + 2) % 3;
        for side in 0..2 {
            let a = side << axis;
            let b = a | (1 << u);
            let c = b | (1 << v);
            let d = a | (1 << v);
            let mut pair = [[a, b, c], [a, c, d]];
            if side == 0 {
                for t in &mut pair {
                    t.swap(1, 2);
                }
            }
            triangles.extend(pair);
        }
    }
    (positions, triangles)
}

fn volume(positions: &[[f64; 3]], triangles: &[[u32; 3]]) -> f64 {
    let Some(origin) = positions.first() else {
        return 0.;
    };
    triangles
        .iter()
        .map(|t| {
            let [a, b, c] =
                t.map(|v| std::array::from_fn::<_, 3, _>(|axis| positions[v as usize][axis] - origin[axis]));
            let cross = [
                b[1] * c[2] - b[2] * c[1],
                b[2] * c[0] - b[0] * c[2],
                b[0] * c[1] - b[1] * c[0],
            ];
            ((a[0] * cross[0] + a[1] * cross[1]) + a[2] * cross[2]) / 6.
        })
        .sum()
}

/// Mutate indices, coordinates and IDs, or check analytic axis-aligned box booleans.
pub fn exercise(bytes: &[u8]) {
    if bytes.len() < 16 {
        return;
    }
    let lo_a = std::array::from_fn(|i| f64::from(bytes[1 + i] as i8) / 16.);
    let hi_a = std::array::from_fn(|i| lo_a[i] + f64::from(bytes[4 + i]) / 16. + 0.0625);
    let lo_b = std::array::from_fn(|i| f64::from(bytes[7 + i] as i8) / 16.);
    let hi_b = std::array::from_fn(|i| lo_b[i] + f64::from(bytes[10 + i]) / 16. + 0.0625);
    let (mut pa, mut ta) = cube(lo_a, hi_a);
    let (pb, tb) = cube(lo_b, hi_b);
    let ids = [bytes[13] as u32; 12];
    let mode = bytes[0] % 8;
    match mode {
        1 => ta[bytes[14] as usize % 12][0] = u32::MAX,
        2 => pa[bytes[14] as usize % 8][0] = f64::NAN,
        3 => {
            ta.pop();
        }
        4 => ta[bytes[14] as usize % 12].swap(1, 2),
        5 => pa[0] = pa[1],
        6 if bytes.len() >= 24 => {
            let mut bits = [0; 8];
            bits.copy_from_slice(&bytes[16..24]);
            pa[bytes[14] as usize % 8][bytes[15] as usize % 3] = f64::from_bits(u64::from_le_bytes(bits));
        }
        _ => {}
    }
    let a = Mesh {
        positions: &pa,
        triangles: &ta,
        source_ids: if mode == 7 { Some(&ids[..11]) } else { None },
    };
    let b = Mesh {
        positions: &pb,
        triangles: &tb,
        source_ids: Some(&ids),
    };
    let analytic = mode == 0;
    let va = (0..3).map(|i| hi_a[i] - lo_a[i]).product::<f64>();
    let vb = (0..3).map(|i| hi_b[i] - lo_b[i]).product::<f64>();
    let intersection = (0..3)
        .map(|i| (hi_a[i].min(hi_b[i]) - lo_a[i].max(lo_b[i])).max(0.))
        .product::<f64>();
    for (op, expected) in [BoolOp::Union, BoolOp::Difference, BoolOp::Intersection]
        .into_iter()
        .zip([va + vb - intersection, va - intersection, intersection])
    {
        let result = boolean(&a, &b, op);
        if analytic {
            assert!(result.is_ok(), "analytic boxes: {result:?}");
        }
        if let Ok(result) = result {
            assert!(verify_closed(&result.as_mesh()).is_ok());
            assert_eq!(result.sources.len(), result.triangles.len());
            for source in &result.sources {
                let input = [a, b][source.operand as usize];
                assert!((source.triangle as usize) < input.triangles.len());
                assert_eq!(
                    source.face,
                    input
                        .source_ids
                        .map_or(source.triangle, |ids| ids[source.triangle as usize])
                );
            }
            assert_eq!(Ok(&result), boolean(&a, &b, op).as_ref());
            if analytic {
                assert!(
                    (volume(&result.positions, &result.triangles) - expected).abs()
                        <= expected.abs().max(1.) * 1e-8
                );
            }
        }
    }
    if analytic {
        let result = boolean_many(&[a, b, a], BoolOp::Intersection);
        assert!(result.is_ok(), "batch: {result:?}");
    }
}

/// Closed sheared cutters with dyadic coordinates, covering non-axis-aligned seams.
pub fn exercise_cutters(bytes: &[u8]) {
    if bytes.len() < 16 {
        return;
    }
    let (pa, ta) = cube([-1.; 3], [1.; 3]);
    let lo = std::array::from_fn(|i| f64::from(bytes[i] as i8) / 64.);
    let hi = std::array::from_fn(|i| lo[i] + f64::from(bytes[3 + i]) / 64. + 0.125);
    let (mut pb, tb) = cube(lo, hi);
    let shear = f64::from(bytes[6] as i8) / 128.;
    for p in &mut pb {
        p[0] += shear * p[1];
        p[2] += f64::from(bytes[7] as i8) / 128. * p[0];
    }
    let ids: Vec<_> = (0..tb.len())
        .map(|i| i as u32 + u32::from(bytes[8]) * 16)
        .collect();
    let a = Mesh {
        positions: &pa,
        triangles: &ta,
        source_ids: None,
    };
    let b = Mesh {
        positions: &pb,
        triangles: &tb,
        source_ids: Some(&ids),
    };
    verify_closed(&a).expect("closed hull fixture");
    verify_closed(&b).expect("invertible shear preserves cutter closure");
    for op in [BoolOp::Union, BoolOp::Difference, BoolOp::Intersection] {
        let result = boolean(&a, &b, op).expect("valid sheared cutter boolean");
        verify_closed(&result.as_mesh()).expect("closed result");
        assert_eq!(result.sources.len(), result.triangles.len());
        for source in &result.sources {
            assert!(source.operand < 2);
            assert!(source.triangle < 12);
            assert_eq!(
                source.face,
                if source.operand == 0 {
                    source.triangle
                } else {
                    ids[source.triangle as usize]
                }
            );
        }
        let va = volume(&pa, &ta);
        let vb = volume(&pb, &tb);
        let vr = volume(&result.positions, &result.triangles);
        let tolerance = (va + vb) * 1e-8;
        match op {
            BoolOp::Union => assert!(vr + tolerance >= va.max(vb) && vr <= va + vb + tolerance),
            BoolOp::Difference => assert!(vr >= -tolerance && vr <= va + tolerance),
            BoolOp::Intersection => assert!(vr >= -tolerance && vr <= va.min(vb) + tolerance),
        }
        assert_eq!(result, boolean(&a, &b, op).expect("repeat"));
    }
}
