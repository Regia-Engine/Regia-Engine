//! Backend-independent mesh boolean acceptance fixtures.

#[cfg(feature = "candidate")]
pub mod adapter;
pub mod diagnostics;
pub mod fixtures;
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
}

/// Adapter contract shared by scratch backends and the production implementation.
pub trait Backend {
    /// Apply an operation without changing either operand.
    fn boolean(a: &Mesh, b: &Mesh, op: Op) -> Result<Output, String>;
}

/// Unimplemented control used to establish failing acceptance tests.
pub struct Pending;
impl Backend for Pending {
    fn boolean(_: &Mesh, _: &Mesh, _: Op) -> Result<Output, String> {
        Err("backend not implemented".into())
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
    let bytes = validation::bytes(&first);
    if bytes != validation::bytes(&second) {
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "candidate")]
    use crate::adapter::Candidate as Selected;
    #[cfg(not(feature = "candidate"))]
    use Pending as Selected;
    macro_rules! fixture {
        ($name:ident, $index:expr) => {
            #[test]
            fn $name() -> Result<(), String> {
                check_case::<Selected>(&fixtures::cases()[$index]).map(|_| ())
            }
        };
    }
    fixture!(overlap, 0);
    fixture!(coplanar_same, 1);
    fixture!(coplanar_opposite, 2);
    fixture!(touching_face, 3);
    fixture!(touching_edge, 4);
    fixture!(touching_vertex, 5);
    fixture!(flush_cutter, 6);
    fixture!(nested, 7);
    fixture!(disjoint, 8);
    fixture!(identical, 9);
    fixture!(thin_sliver, 10);
    fixture!(through_hole, 11);
    fixture!(cross_cut, 12);
    fixture!(small_scale, 13);
    fixture!(translated, 14);
    fixture!(retriangulated, 15);
    fixture!(hollow_shell, 16);
    fixture!(disconnected, 17);
    fixture!(oblique, 18);
    fixture!(shared_diagonal, 19);

    #[test]
    fn source_regions_preserved() -> Result<(), String> {
        for mut case in fixtures::cases() {
            for m in [&mut case.a, &mut case.b] {
                m.faces = (0..m.triangles.len()).map(|i| i as u32 + 1000).collect();
            }
            for op in [Op::Union, Op::Difference, Op::Intersection] {
                let output = Selected::boolean(&case.a, &case.b, op)?;
                validation::contained_sources(&output, [&case.a, &case.b])?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "release timing for two 200,000-triangle hulls"]
    fn hull_200k_pair() -> Result<(), String> {
        check_case::<Selected>(&fixtures::large()).map(|_| ())
    }
}
