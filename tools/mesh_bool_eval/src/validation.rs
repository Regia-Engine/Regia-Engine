//! Independent topology, provenance and byte checks for boolean adapters.
use crate::{Mesh, Op, Output};
use std::collections::BTreeMap;

fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|k| a[k] - b[k])
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    (a[0] * b[0] + a[1] * b[1]) + a[2] * b[2]
}
fn normal(m: &Mesh, t: [u32; 3]) -> [f64; 3] {
    let [a, b, c] = t.map(|i| m.positions[i as usize]);
    cross(sub(b, a), sub(c, a))
}

/// Require two oppositely directed incidences per indexed edge and nonzero faces.
pub fn closed(m: &Mesh) -> Result<(), String> {
    if m.positions.iter().flatten().any(|v| !v.is_finite()) {
        return Err("nonfinite position".into());
    }
    let mut edges = BTreeMap::<(u32, u32), Vec<(usize, bool)>>::new();
    for (face, &t) in m.triangles.iter().enumerate() {
        if t.iter().any(|&i| i as usize >= m.positions.len()) {
            return Err(format!("face {face}: invalid index"));
        }
        let n = normal(m, t);
        if n == [0.; 3] || n.iter().any(|v| !v.is_finite()) {
            return Err(format!("face {face}: degenerate"));
        }
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            edges.entry((a.min(b), a.max(b))).or_default().push((face, a < b));
        }
    }
    for (edge, faces) in edges {
        if faces.len() != 2 || faces[0].1 == faces[1].1 {
            return Err(format!("edge {edge:?}: incidences {faces:?}"));
        }
    }
    Ok(())
}

/// Signed tetrahedral volume about a nearby origin to reduce cancellation.
pub fn volume(m: &Mesh) -> f64 {
    let origin = m.positions.first().copied().unwrap_or([0.; 3]);
    m.triangles
        .iter()
        .map(|t| {
            let [a, b, c] = t.map(|i| sub(m.positions[i as usize], origin));
            dot(a, cross(b, c)) / 6.
        })
        .sum()
}

/// Validate source coverage, face identity, source plane and oriented normals.
pub fn provenance(out: &Output, inputs: [&Mesh; 2], op: Op) -> Result<(), String> {
    if out.sources.len() != out.mesh.triangles.len() {
        return Err("missing face provenance".into());
    }
    let scales = inputs.map(|input| {
        input
            .positions
            .iter()
            .flatten()
            .fold(1_f64, |a, b| a.max(b.abs()))
    });
    for (face, (&triangle, source)) in out.mesh.triangles.iter().zip(&out.sources).enumerate() {
        let input = inputs
            .get(source.operand as usize)
            .ok_or("invalid operand provenance")?;
        let source_triangle = *input
            .triangles
            .get(source.triangle as usize)
            .ok_or("invalid source triangle")?;
        if input.faces.get(source.triangle as usize) != Some(&source.face) {
            return Err(format!("face {face}: source face mismatch"));
        }
        let expected = normal(input, source_triangle);
        let got = normal(&out.mesh, triangle);
        let reversed = matches!(op, Op::Difference) && source.operand == 1;
        if (dot(expected, got) > 0.) == reversed {
            return Err(format!("face {face}: source winding mismatch"));
        }
        let p = input.positions[source_triangle[0] as usize];
        let scale = scales[source.operand as usize];
        let tolerance = expected.iter().map(|v| v.abs()).sum::<f64>() * scale * 1e-9;
        for index in triangle {
            if dot(expected, sub(out.mesh.positions[index as usize], p)).abs() > tolerance {
                return Err(format!("face {face}: lies off source plane"));
            }
        }
    }
    Ok(())
}

/// Exact little-endian bytes, including topology and provenance, without sorting.
pub fn bytes(out: &Output) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(&(out.mesh.positions.len() as u64).to_le_bytes());
    b.extend_from_slice(&(out.mesh.triangles.len() as u64).to_le_bytes());
    for v in out.mesh.positions.iter().flatten() {
        b.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    for i in out.mesh.triangles.iter().flatten() {
        b.extend_from_slice(&i.to_le_bytes());
    }
    for s in &out.sources {
        for i in [s.operand, s.face, s.triangle] {
            b.extend_from_slice(&i.to_le_bytes());
        }
    }
    b
}

/// FNV-1a digest for printed comparison; assertions compare full bytes.
pub fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

/// Check the stronger interpretation that each output triangle lies in its source triangle.
/// Coplanar retessellation can preserve a source plane while failing this check.
pub fn contained_sources(out: &Output, inputs: [&Mesh; 2]) -> Result<(), String> {
    for (face, (triangle, source)) in out.mesh.triangles.iter().zip(&out.sources).enumerate() {
        let m = inputs
            .get(source.operand as usize)
            .ok_or("invalid source operand")?;
        let t = *m
            .triangles
            .get(source.triangle as usize)
            .ok_or("invalid source triangle")?;
        let [a, b, c] = t.map(|i| m.positions[i as usize]);
        let n = cross(sub(b, a), sub(c, a));
        let tolerance = dot(n, n) * 1e-8;
        for &index in triangle {
            let p = out.mesh.positions[index as usize];
            for (u, v) in [(a, b), (b, c), (c, a)] {
                if dot(cross(sub(v, u), sub(p, u)), n) < -tolerance {
                    return Err(format!(
                        "output face {face} extends beyond operand {} triangle {} (face {})",
                        source.operand, source.triangle, source.face
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{cases, grid_box, large};

    #[test]
    fn fixture_inputs_are_closed_and_volumes_are_consistent() -> Result<(), String> {
        for case in cases() {
            closed(&case.a)?;
            closed(&case.b)?;
            let [union, difference, intersection] = case.volumes;
            let tolerance = union.abs().max(1e-8) * 1e-7;
            assert!(
                (volume(&case.a) - difference - intersection).abs() < tolerance,
                "{} first operand",
                case.name
            );
            assert!(
                (volume(&case.a) + volume(&case.b) - union - intersection).abs() < tolerance,
                "{} inclusion/exclusion",
                case.name
            );
        }
        Ok(())
    }

    #[test]
    fn validator_rejects_an_open_edge_and_flipped_triangle() {
        let mut mesh = grid_box([0.; 3], [1.; 3], [1; 3]);
        mesh.triangles[0].swap(1, 2);
        assert!(closed(&mesh).is_err());
        mesh.triangles[0].swap(1, 2);
        mesh.triangles.pop();
        assert!(closed(&mesh).is_err());
    }

    #[test]
    fn validator_rejects_a_zero_area_face() {
        let mut mesh = grid_box([0.; 3], [1.; 3], [1; 3]);
        mesh.triangles[0][1] = mesh.triangles[0][0];
        assert!(closed(&mesh).is_err());
    }

    #[test]
    fn large_fixture_has_exactly_200k_triangles_per_operand() {
        let case = large();
        assert_eq!(case.a.triangles.len(), 200_000);
        assert_eq!(case.b.triangles.len(), 200_000);
    }
}
