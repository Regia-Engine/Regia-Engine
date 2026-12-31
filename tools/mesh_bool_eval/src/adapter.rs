//! Scratch boolmesh adapter; backend sources are supplied separately.
use crate::{Backend, Mesh, Op, Output, Source};
use boolmesh::prelude::{Manifold, OpType};

/// Boolmesh candidate, with original sources on PR #21 and value-carried IDs on head.
pub struct Candidate;

fn input(m: &Mesh, operand: u32) -> Result<Manifold<boolmesh::Vec3>, String> {
    let positions: Vec<f64> = m.positions.iter().flatten().copied().collect();
    let triangles: Vec<usize> = m.triangles.iter().flatten().map(|&i| i as usize).collect();
    let mut values = Vec::new();
    if !cfg!(feature = "pr21") || cfg!(feature = "value_sources") {
        for (i, &face) in m.faces.iter().enumerate() {
            values.extend([boolmesh::Vec3::new(f64::from(operand), f64::from(face), i as f64); 3]);
        }
    }
    let mut manifold = Manifold::new_with_values(&positions, &triangles, &values)?;
    if cfg!(feature = "strict_sources") {
        for (i, group) in manifold.coplanar.iter_mut().enumerate() {
            *group = i as i32;
        }
    }
    Ok(manifold)
}

impl Backend for Candidate {
    fn boolean(a: &Mesh, b: &Mesh, op: Op) -> Result<Output, String> {
        let start = std::time::Instant::now();
        #[cfg(feature = "pr21")]
        let inputs = [a, b];
        let a = input(a, 0)?;
        let b = input(b, 1)?;
        let built = start.elapsed();
        let kernel_start = std::time::Instant::now();
        let operation = match op {
            Op::Union => OpType::Add,
            Op::Difference => OpType::Subtract,
            Op::Intersection => OpType::Intersect,
        };
        #[cfg(feature = "pr21")]
        let (m, native_sources) = match boolmesh::compute_boolean_with_sources(&a, &b, operation) {
            Ok(result) => result,
            Err(boolmesh::BooleanError::Empty) => return Ok(Output::default()),
            Err(error) => return Err(error.to_string()),
        };
        #[cfg(not(feature = "pr21"))]
        let m = boolmesh::compute_boolean(&a, &b, operation)?;
        if std::env::var_os("MESH_BOOL_TIMING").is_some() {
            eprintln!(
                "phase {op:?} build={:.6}s kernel={:.6}s input_faces={}/{} output_faces={}",
                built.as_secs_f64(),
                kernel_start.elapsed().as_secs_f64(),
                a.nf,
                b.nf,
                m.nf
            );
        }
        let triangles: Vec<[u32; 3]> =
            m.hs.as_chunks::<3>()
                .0
                .iter()
                .map(|h| [h[0].tail as u32, h[1].tail as u32, h[2].tail as u32])
                .collect();
        #[cfg(feature = "pr21")]
        let sources = native_sources
            .iter()
            .map(|s| {
                let s = s.ok_or("missing native source")?;
                let face = *inputs
                    .get(s.operand)
                    .and_then(|m| m.faces.get(s.triangle))
                    .ok_or("invalid source")?;
                Ok(Source {
                    operand: s.operand as u32,
                    face,
                    triangle: s.triangle as u32,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        #[cfg(not(feature = "pr21"))]
        let sources = m
            .vals
            .as_chunks::<3>()
            .0
            .iter()
            .map(|v| {
                let v = v[0];
                if !v.is_finite() || (v - v.round()).abs().max_element() > 1e-6 {
                    return Err("interpolated provenance is not integral".into());
                }
                Ok(Source {
                    operand: v.x.round() as u32,
                    face: v.y.round() as u32,
                    triangle: v.z.round() as u32,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Output {
            mesh: Mesh {
                positions: m.ps.iter().map(|p| p.to_array()).collect(),
                triangles,
                faces: Vec::new(),
            },
            sources,
        })
    }
}
