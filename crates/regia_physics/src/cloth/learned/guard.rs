// SPDX-License-Identifier: MPL-2.0
//! Fault guard of the learned cloth solver (spec 55 § 11.6).
//!
//! A substep faults when any position, velocity, gradient or network output is NaN or infinite,
//! when a free vertex moves farther than [`MAX_SUBSTEP_DISPLACEMENT`] in one substep, or when a
//! triangle edge is longer than [`MAX_EDGE_STRETCH_RATIO`] times its rest length. A faulted
//! garment is reset to its skinned pose with zero velocity on the same substep, so a bad buffer
//! is never published, and the fault is counted. Each garment owns its buffers and flags: a
//! fault in one never touches another.
//!
//! This module holds the pieces shared by the CPU reference solver and the GPU solver: the fault
//! kinds and their codes, the thresholds, the rest edge lengths the stretch check reads, and the
//! CPU form of each check.

use glam::DVec3;

use super::{FLAG_EXPLOSION, FLAG_NON_FINITE, LearnedEnergyMesh};

/// Largest distance in meters a free vertex may travel in one substep.
pub const MAX_SUBSTEP_DISPLACEMENT: f32 = 0.5;
/// Largest ratio of a triangle edge length to its rest length.
pub const MAX_EDGE_STRETCH_RATIO: f32 = 5.0;
/// Error code carried by every guard trip.
pub const SOLVER_FAULT_CODE: &str = "cloth_solver_fault";

/// Kind of fault that made the guard reset a garment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SolverFault {
    /// A position, velocity, gradient or network output was NaN or infinite.
    NonFinite,
    /// A vertex moved too far in one substep or an edge stretched past the allowed ratio.
    Explosion,
}

impl SolverFault {
    /// Stable error code of a guard trip.
    #[must_use]
    pub const fn code(self) -> &'static str {
        SOLVER_FAULT_CODE
    }

    /// Fallback reason reported for the garment: `"nan_guard"` or `"explosion_guard"`.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::NonFinite => "nan_guard",
            Self::Explosion => "explosion_guard",
        }
    }

    /// Status flag bit of this fault.
    #[must_use]
    pub const fn flag(self) -> u32 {
        match self {
            Self::NonFinite => FLAG_NON_FINITE,
            Self::Explosion => FLAG_EXPLOSION,
        }
    }
}

/// Fault recorded in a status flag word, if any. A non-finite value outranks an explosion,
/// because a NaN usually trips the distance checks too.
#[must_use]
pub const fn classify_flags(flags: u32) -> Option<SolverFault> {
    if flags & FLAG_NON_FINITE != 0 {
        Some(SolverFault::NonFinite)
    } else if flags & FLAG_EXPLOSION != 0 {
        Some(SolverFault::Explosion)
    } else {
        None
    }
}

/// Rest edge lengths of one triangle for the stretch check (WGSL `GuardTriangle`, 32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[cfg_attr(feature = "cloth-gpu", derive(bytemuck::Pod, bytemuck::Zeroable))]
pub struct GpuGuardTriangle {
    /// Vertex indices `a, b, c`; the fourth lane is unused.
    pub indices: [u32; 4],
    /// Rest lengths of edges `ab`, `ac`, `bc` in meters; the fourth lane is unused. A length that
    /// is not positive switches the check off for that edge.
    pub rest: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<GpuGuardTriangle>() == 32);

/// Rest edge lengths of every triangle of `mesh`, recovered from the inverse rest-shape matrices.
/// A triangle whose matrix cannot be inverted keeps its indices with all checks switched off.
#[must_use]
pub fn guard_triangles(mesh: &LearnedEnergyMesh) -> Vec<GpuGuardTriangle> {
    mesh.triangles
        .iter()
        .map(|tri| {
            let [inv00, inv01, inv10, inv11] = tri.dm_inv.map(f64::from);
            let det = inv00 * inv11 - inv01 * inv10;
            let mut rest = [0.0_f32; 4];
            if det.is_finite() && det.abs() > 1.0e-30 {
                // Columns of the rest-shape matrix are the pattern-space edges `ab` and `ac`.
                let ab = (inv11 / det, -inv10 / det);
                let ac = (-inv01 / det, inv00 / det);
                let lengths = [
                    ab.0.hypot(ab.1),
                    ac.0.hypot(ac.1),
                    (ac.0 - ab.0).hypot(ac.1 - ab.1),
                ];
                if lengths.iter().all(|len| len.is_finite()) {
                    rest = [lengths[0] as f32, lengths[1] as f32, lengths[2] as f32, 0.0];
                }
            }
            GpuGuardTriangle {
                indices: [tri.indices[0], tri.indices[1], tri.indices[2], 0],
                rest,
            }
        })
        .collect()
}

/// True when every vector of `values` is finite.
#[must_use]
pub fn all_finite(values: &[DVec3]) -> bool {
    values.iter().all(|v| v.is_finite())
}

/// Stretch check of the accepted positions: [`SolverFault::NonFinite`] when an edge length is not
/// finite, [`SolverFault::Explosion`] when an edge is longer than [`MAX_EDGE_STRETCH_RATIO`] times
/// its rest length, `None` when every edge passes. Triangles naming a vertex out of range are
/// skipped.
#[must_use]
pub fn check_edges(positions: &[DVec3], triangles: &[GpuGuardTriangle]) -> Option<SolverFault> {
    let mut exploded = false;
    for tri in triangles {
        let (Some(a), Some(b), Some(c)) = (
            positions.get(tri.indices[0] as usize),
            positions.get(tri.indices[1] as usize),
            positions.get(tri.indices[2] as usize),
        ) else {
            continue;
        };
        let lengths = [(*b - *a).length(), (*c - *a).length(), (*c - *b).length()];
        if lengths.iter().any(|len| !len.is_finite()) {
            return Some(SolverFault::NonFinite);
        }
        for (len, rest) in lengths.iter().zip(&tri.rest) {
            let rest = f64::from(*rest);
            if rest > 0.0 && *len > f64::from(MAX_EDGE_STRETCH_RATIO) * rest {
                exploded = true;
            }
        }
    }
    exploded.then_some(SolverFault::Explosion)
}

/// Fault totals of one garment since its solver was created.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FaultCounters {
    /// Substeps that ended in a non-finite fault.
    pub nan_faults: u64,
    /// Substeps that ended in an explosion fault.
    pub explosion_faults: u64,
}

impl FaultCounters {
    /// Counts one fault.
    pub fn record(&mut self, fault: SolverFault) {
        match fault {
            SolverFault::NonFinite => self.nan_faults += 1,
            SolverFault::Explosion => self.explosion_faults += 1,
        }
    }

    /// Total faults of both kinds.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.nan_faults + self.explosion_faults
    }
}

#[cfg(test)]
mod tests {
    use glam::Vec3;

    use super::super::{FLAG_ACCUM_CLAMPED, FLAG_REFRESH_NEEDED, LearnedTriangle, LearnedVertex};
    use super::*;

    #[test]
    fn flags_classify_with_non_finite_first() {
        assert_eq!(classify_flags(0), None);
        assert_eq!(classify_flags(FLAG_ACCUM_CLAMPED | FLAG_REFRESH_NEEDED), None);
        assert_eq!(classify_flags(FLAG_EXPLOSION), Some(SolverFault::Explosion));
        assert_eq!(
            classify_flags(FLAG_NON_FINITE | FLAG_EXPLOSION),
            Some(SolverFault::NonFinite)
        );
        assert_eq!(SolverFault::NonFinite.code(), "cloth_solver_fault");
        assert_eq!(SolverFault::Explosion.code(), "cloth_solver_fault");
        assert_eq!(SolverFault::NonFinite.reason(), "nan_guard");
        assert_eq!(SolverFault::Explosion.reason(), "explosion_guard");
        assert_eq!(SolverFault::Explosion.flag(), FLAG_EXPLOSION);
    }

    #[test]
    fn rest_edges_come_back_from_the_rest_shape_matrix() {
        let rest = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.3, 0.0, 0.0),
            Vec3::new(0.1, 0.0, 0.4),
        ];
        let vertex = LearnedVertex {
            mass: 0.01,
            attach: 0.0,
            contact_radius: 0.005,
            friction: 0.3,
            pin: false,
            layer: 0,
        };
        let mesh = LearnedEnergyMesh {
            vertices: vec![vertex; 3],
            triangles: vec![
                LearnedTriangle::from_rest_3d([0, 1, 2], 0, &rest, 100.0, 100.0).expect("triangle"),
            ],
            hinges: Vec::new(),
            stitches: Vec::new(),
            tets: Vec::new(),
        };
        let tris = guard_triangles(&mesh);
        assert_eq!(tris.len(), 1);
        assert_eq!(tris[0].indices, [0, 1, 2, 0]);
        let expected = [
            0.3_f32,
            (0.1_f32 * 0.1 + 0.4 * 0.4).sqrt(),
            (0.2_f32 * 0.2 + 0.4 * 0.4).sqrt(),
        ];
        for (got, want) in tris[0].rest.iter().zip(expected) {
            assert!((got - want).abs() < 1.0e-5, "{got} vs {want}");
        }

        let at_rest: Vec<DVec3> = rest.iter().map(|p| p.as_dvec3()).collect();
        assert_eq!(check_edges(&at_rest, &tris), None);
        let mut stretched = at_rest.clone();
        stretched[1] = DVec3::new(1.6, 0.0, 0.0);
        assert_eq!(check_edges(&stretched, &tris), Some(SolverFault::Explosion));
        let mut broken = at_rest;
        broken[2].y = f64::NAN;
        assert_eq!(check_edges(&broken, &tris), Some(SolverFault::NonFinite));
        assert!(!all_finite(&broken));
    }

    #[test]
    fn counters_keep_the_two_kinds_apart() {
        let mut counters = FaultCounters::default();
        counters.record(SolverFault::NonFinite);
        counters.record(SolverFault::Explosion);
        counters.record(SolverFault::Explosion);
        assert_eq!(
            (counters.nan_faults, counters.explosion_faults, counters.total()),
            (1, 2, 3)
        );
    }
}
