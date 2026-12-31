// SPDX-License-Identifier: MPL-2.0
//! Backend-independent mesh boolean acceptance fixtures.

#[path = "../../../../tools/mesh_bool_eval/src/fixtures.rs"]
pub mod fixtures;
#[path = "../../../../tools/mesh_bool_eval/src/validation.rs"]
pub mod validation;

/// Closed triangle mesh with application face identifiers.
#[derive(Clone, Debug, Default)]
pub struct Mesh {
    /// Cartesian positions.
    pub positions: Vec<[f64; 3]>,
    /// Counterclockwise triangles viewed from outside the solid.
    pub triangles: Vec<[u32; 3]>,
    /// Application face ID for each triangle.
    pub faces: Vec<u32>,
}

/// Set operation.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Points inside either solid.
    Union,
    /// Points inside the first solid and outside the second.
    Difference,
    /// Points inside both solids.
    Intersection,
}

/// Original triangle associated with one output triangle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    /// Index of the operand.
    pub operand: u32,
    /// Application face identifier.
    pub face: u32,
    /// Original triangle index.
    pub triangle: u32,
}

/// Geometry and face provenance returned by a backend.
#[derive(Clone, Debug, Default)]
pub struct Output {
    /// Result geometry.
    pub mesh: Mesh,
    /// One source for each output triangle.
    pub sources: Vec<Source>,
    /// Output edges crossing operand provenance.
    pub seam_edges: Vec<[u32; 2]>,
}

/// Adapter contract shared by scratch backends and the production implementation.
pub trait Backend {
    /// Apply an operation without changing either operand.
    fn boolean(a: &Mesh, b: &Mesh, op: Op) -> Result<Output, String>;
}

/// Production adapter under the independent acceptance contract.
pub struct Selected;
impl Backend for Selected {
    fn boolean(a: &Mesh, b: &Mesh, op: Op) -> Result<Output, String> {
        fn mesh(m: &Mesh) -> regia_mesh_bool::Mesh<'_> {
            regia_mesh_bool::Mesh {
                positions: &m.positions,
                triangles: &m.triangles,
                source_ids: Some(&m.faces),
            }
        }
        let op = match op {
            Op::Union => regia_mesh_bool::BoolOp::Union,
            Op::Difference => regia_mesh_bool::BoolOp::Difference,
            Op::Intersection => regia_mesh_bool::BoolOp::Intersection,
        };
        let out = regia_mesh_bool::boolean(&mesh(a), &mesh(b), op).map_err(|e| e.to_string())?;
        Ok(Output {
            mesh: Mesh {
                positions: out.positions,
                triangles: out.triangles,
                faces: Vec::new(),
            },
            seam_edges: out.seam_edges,
            sources: out
                .sources
                .iter()
                .map(|s| Source {
                    operand: s.operand,
                    face: s.face,
                    triangle: s.triangle,
                })
                .collect(),
        })
    }
}

/// Check one operation, including exact bytes from two independent calls.
pub fn check_operation<B: Backend>(case: &fixtures::Case, op: Op, expected: f64) -> Result<u64, String> {
    let run = || B::boolean(&case.a, &case.b, op);
    let first = run().map_err(|e| format!("{op:?}: {e}"))?;
    let second = run().map_err(|e| format!("{op:?}: repeat: {e}"))?;
    validation::closed(&first.mesh).map_err(|e| format!("{op:?}: {e}"))?;
    validation::provenance(&first, [&case.a, &case.b], op)?;
    let actual = validation::volume(&first.mesh);
    let tolerance = expected.abs().max(1e-8) * 1e-7;
    if (actual - expected).abs() > tolerance {
        return Err(format!("{op:?}: volume {actual:.17e}, expected {expected:.17e}"));
    }
    let bytes = full_bytes(&first);
    if bytes != full_bytes(&second) {
        return Err(format!("{op:?}: output bytes differ between runs"));
    }
    Ok(validation::hash(&bytes))
}

/// Run all three operations, checking topology, volume, provenance and exact bytes.
pub fn check_case<B: Backend>(case: &fixtures::Case) -> Result<Vec<u64>, String> {
    validation::closed(&case.a)?;
    validation::closed(&case.b)?;
    [Op::Union, Op::Difference, Op::Intersection]
        .into_iter()
        .zip(case.volumes)
        .map(|(op, expected)| check_operation::<B>(case, op, expected))
        .collect()
}

/// Encode geometry, provenance and seams explicitly in little-endian order.
pub fn full_bytes(output: &Output) -> Vec<u8> {
    let mut bytes = validation::bytes(output);
    bytes.extend_from_slice(&(output.seam_edges.len() as u64).to_le_bytes());
    for vertex in output.seam_edges.iter().flatten() {
        bytes.extend_from_slice(&vertex.to_le_bytes());
    }
    bytes
}
