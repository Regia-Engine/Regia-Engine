// SPDX-License-Identifier: MPL-2.0
//! Deterministic any-angle 3D flight pathfinding over [`FlightOctree`] (ADR-17305).
//!
//! Implements Lazy Theta* (Nash, Koenig, Tovey, AAAI-10) with exact integer-rational supercover
//! hierarchical 3D DDA line-of-sight (Amanatides & Woo 1987), start/goal snapping to the nearest
//! free constraint-valid voxel, altitude band / ceiling / no-fly volume constraints, node-size
//! travel costs (open sky cheap, tight obstacle-adjacent space dearer), clearance-preserving path
//! smoothing, and a resumable time-sliced job API ([`FlightPathJob`]).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::{
    FACE_DELTAS, FLIGHT_NAV_BITS_VERSION, FlightNodeId, FlightOctree, Fnv64, NodeKind, NodeLink, clamp_mm,
    leaf_bit, opposite_face,
};

/// Default start/goal snap search radius in millimeters (8 m).
pub const FLIGHT_SNAP_RADIUS_DEFAULT_MM: i32 = 8_000;

/// Default maximum node expansions for one path query.
pub const FLIGHT_MAX_EXPANSIONS_DEFAULT: u32 = 32_768;

/// Maximum no-fly volumes accepted by one query.
pub const FLIGHT_MAX_NO_FLY_VOLUMES: usize = 1024;

/// Maximum iterations of clearance-preserving corner smoothing.
pub const FLIGHT_MAX_SMOOTH_ITERATIONS: u8 = 8;

/// Fixed-point denominator (`2^20`) for segment cost integration along hierarchical 3D DDA steps.
const TRACE_FP_ONE: u64 = 1 << 20;

/// A 3D forbidden region that flying paths must stay outside (inflated by the octree's
/// `agent_radius_mm`). All coordinates are integer millimeters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoFlyVolume {
    /// Axis-aligned forbidden box (`min_mm` and `max_mm` may be passed in any order).
    Box {
        /// One corner in millimeters.
        min_mm: [i32; 3],
        /// Opposite corner in millimeters.
        max_mm: [i32; 3],
    },
    /// Upright cylinder standing on `base_mm` (center of bottom disc).
    Cylinder {
        /// Center of bottom disc in millimeters.
        base_mm: [i32; 3],
        /// Horizontal radius in millimeters (`> 0`).
        radius_mm: i32,
        /// Height above `base_mm` in millimeters (`> 0`).
        height_mm: i32,
    },
    /// Sphere centered at `center_mm`.
    Sphere {
        /// Sphere center in millimeters.
        center_mm: [i32; 3],
        /// Sphere radius in millimeters (`> 0`).
        radius_mm: i32,
    },
}

/// Classification of an axis-aligned box against constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoxClass {
    /// Wholly inside allowed airspace.
    Clear,
    /// Straddles a constraint boundary (altitude limit or no-fly surface).
    Partial,
    /// Wholly forbidden.
    Blocked,
}

impl NoFlyVolume {
    /// Validates and normalizes the volume (orders box corners).
    pub fn validated(self) -> Result<Self, FlightQueryError> {
        match self {
            Self::Box { min_mm, max_mm } => {
                let lo = [
                    min_mm[0].min(max_mm[0]),
                    min_mm[1].min(max_mm[1]),
                    min_mm[2].min(max_mm[2]),
                ];
                let hi = [
                    min_mm[0].max(max_mm[0]),
                    min_mm[1].max(max_mm[1]),
                    min_mm[2].max(max_mm[2]),
                ];
                if lo[0] == hi[0] || lo[1] == hi[1] || lo[2] == hi[2] {
                    return Err(FlightQueryError::InvalidInput(
                        "no-fly box must have positive extent on all three axes",
                    ));
                }
                Ok(Self::Box {
                    min_mm: lo,
                    max_mm: hi,
                })
            }
            Self::Cylinder {
                base_mm,
                radius_mm,
                height_mm,
            } => {
                if radius_mm <= 0 || height_mm <= 0 {
                    return Err(FlightQueryError::InvalidInput(
                        "no-fly cylinder radius and height must be positive",
                    ));
                }
                Ok(Self::Cylinder {
                    base_mm,
                    radius_mm,
                    height_mm,
                })
            }
            Self::Sphere { center_mm, radius_mm } => {
                if radius_mm <= 0 {
                    return Err(FlightQueryError::InvalidInput(
                        "no-fly sphere radius must be positive",
                    ));
                }
                Ok(Self::Sphere { center_mm, radius_mm })
            }
        }
    }

    /// Whether point `p` (millimeters) falls inside this volume inflated by `inflate_mm`.
    fn contains_point(&self, p: [i64; 3], inflate_mm: i64) -> bool {
        match *self {
            Self::Box { min_mm, max_mm } => {
                let lo = [
                    i64::from(min_mm[0].min(max_mm[0])) - inflate_mm,
                    i64::from(min_mm[1].min(max_mm[1])) - inflate_mm,
                    i64::from(min_mm[2].min(max_mm[2])) - inflate_mm,
                ];
                let hi = [
                    i64::from(min_mm[0].max(max_mm[0])) + inflate_mm,
                    i64::from(min_mm[1].max(max_mm[1])) + inflate_mm,
                    i64::from(min_mm[2].max(max_mm[2])) + inflate_mm,
                ];
                p[0] >= lo[0]
                    && p[0] <= hi[0]
                    && p[1] >= lo[1]
                    && p[1] <= hi[1]
                    && p[2] >= lo[2]
                    && p[2] <= hi[2]
            }
            Self::Cylinder {
                base_mm,
                radius_mm,
                height_mm,
            } => {
                let y_lo = i64::from(base_mm[1]) - inflate_mm;
                let y_hi = i64::from(base_mm[1]) + i64::from(height_mm) + inflate_mm;
                if p[1] < y_lo || p[1] > y_hi {
                    return false;
                }
                let dx = i128::from(p[0] - i64::from(base_mm[0]));
                let dz = i128::from(p[2] - i64::from(base_mm[2]));
                let r = i128::from(i64::from(radius_mm) + inflate_mm);
                dx * dx + dz * dz <= r * r
            }
            Self::Sphere { center_mm, radius_mm } => {
                let dx = i128::from(p[0] - i64::from(center_mm[0]));
                let dy = i128::from(p[1] - i64::from(center_mm[1]));
                let dz = i128::from(p[2] - i64::from(center_mm[2]));
                let r = i128::from(i64::from(radius_mm) + inflate_mm);
                dx * dx + dy * dy + dz * dz <= r * r
            }
        }
    }

    /// Classifies axis-aligned box `[lo, hi]` against this volume inflated by `inflate_mm`.
    fn classify_box(&self, lo: [i64; 3], hi: [i64; 3], inflate_mm: i64) -> BoxClass {
        match *self {
            Self::Box { min_mm, max_mm } => {
                let vlo = [
                    i64::from(min_mm[0].min(max_mm[0])) - inflate_mm,
                    i64::from(min_mm[1].min(max_mm[1])) - inflate_mm,
                    i64::from(min_mm[2].min(max_mm[2])) - inflate_mm,
                ];
                let vhi = [
                    i64::from(min_mm[0].max(max_mm[0])) + inflate_mm,
                    i64::from(min_mm[1].max(max_mm[1])) + inflate_mm,
                    i64::from(min_mm[2].max(max_mm[2])) + inflate_mm,
                ];
                if hi[0] < vlo[0]
                    || lo[0] > vhi[0]
                    || hi[1] < vlo[1]
                    || lo[1] > vhi[1]
                    || hi[2] < vlo[2]
                    || lo[2] > vhi[2]
                {
                    BoxClass::Clear
                } else if lo[0] >= vlo[0]
                    && hi[0] <= vhi[0]
                    && lo[1] >= vlo[1]
                    && hi[1] <= vhi[1]
                    && lo[2] >= vlo[2]
                    && hi[2] <= vhi[2]
                {
                    BoxClass::Blocked
                } else {
                    BoxClass::Partial
                }
            }
            Self::Cylinder {
                base_mm,
                radius_mm,
                height_mm,
            } => {
                let y_lo = i64::from(base_mm[1]) - inflate_mm;
                let y_hi = i64::from(base_mm[1]) + i64::from(height_mm) + inflate_mm;
                if hi[1] < y_lo || lo[1] > y_hi {
                    return BoxClass::Clear;
                }
                let cx = i64::from(base_mm[0]);
                let cz = i64::from(base_mm[2]);
                let r = i128::from(i64::from(radius_mm) + inflate_mm);
                let r2 = r * r;
                // Closest XZ point of box to cylinder axis.
                let nx = i128::from(cx.clamp(lo[0], hi[0]) - cx);
                let nz = i128::from(cz.clamp(lo[2], hi[2]) - cz);
                if nx * nx + nz * nz > r2 {
                    return BoxClass::Clear;
                }
                // Farthest XZ corner of box from cylinder axis.
                let fx = i128::from((lo[0] - cx).abs().max((hi[0] - cx).abs()));
                let fz = i128::from((lo[2] - cz).abs().max((hi[2] - cz).abs()));
                if lo[1] >= y_lo && hi[1] <= y_hi && fx * fx + fz * fz <= r2 {
                    BoxClass::Blocked
                } else {
                    BoxClass::Partial
                }
            }
            Self::Sphere { center_mm, radius_mm } => {
                let cx = i64::from(center_mm[0]);
                let cy = i64::from(center_mm[1]);
                let cz = i64::from(center_mm[2]);
                let r = i128::from(i64::from(radius_mm) + inflate_mm);
                let r2 = r * r;
                let nx = i128::from(cx.clamp(lo[0], hi[0]) - cx);
                let ny = i128::from(cy.clamp(lo[1], hi[1]) - cy);
                let nz = i128::from(cz.clamp(lo[2], hi[2]) - cz);
                if nx * nx + ny * ny + nz * nz > r2 {
                    return BoxClass::Clear;
                }
                let fx = i128::from((lo[0] - cx).abs().max((hi[0] - cx).abs()));
                let fy = i128::from((lo[1] - cy).abs().max((hi[1] - cy).abs()));
                let fz = i128::from((lo[2] - cz).abs().max((hi[2] - cz).abs()));
                if fx * fx + fy * fy + fz * fz <= r2 {
                    BoxClass::Blocked
                } else {
                    BoxClass::Partial
                }
            }
        }
    }

    /// Exact integer-arithmetic segment intersection test against this volume inflated by
    /// `inflate_mm`.
    fn intersects_segment(&self, a: [i64; 3], b: [i64; 3], inflate_mm: i64) -> bool {
        if self.contains_point(a, inflate_mm) || self.contains_point(b, inflate_mm) {
            return true;
        }
        match *self {
            Self::Box { min_mm, max_mm } => {
                let lo = [
                    i64::from(min_mm[0].min(max_mm[0])) - inflate_mm,
                    i64::from(min_mm[1].min(max_mm[1])) - inflate_mm,
                    i64::from(min_mm[2].min(max_mm[2])) - inflate_mm,
                ];
                let hi = [
                    i64::from(min_mm[0].max(max_mm[0])) + inflate_mm,
                    i64::from(min_mm[1].max(max_mm[1])) + inflate_mm,
                    i64::from(min_mm[2].max(max_mm[2])) + inflate_mm,
                ];
                segment_intersects_aabb(a, b, lo, hi)
            }
            Self::Sphere { center_mm, radius_mm } => {
                let c = [
                    i128::from(center_mm[0]),
                    i128::from(center_mm[1]),
                    i128::from(center_mm[2]),
                ];
                let r = i128::from(i64::from(radius_mm) + inflate_mm);
                let ab = [
                    i128::from(b[0] - a[0]),
                    i128::from(b[1] - a[1]),
                    i128::from(b[2] - a[2]),
                ];
                let ac = [
                    c[0] - i128::from(a[0]),
                    c[1] - i128::from(a[1]),
                    c[2] - i128::from(a[2]),
                ];
                let len_sq = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
                if len_sq == 0 {
                    return false;
                }
                let proj = ac[0] * ab[0] + ac[1] * ab[1] + ac[2] * ab[2];
                if proj <= 0 || proj >= len_sq {
                    return false;
                }
                // Squared perpendicular distance: |ac x ab|^2 <= r^2 * len_sq.
                let cx = ac[1] * ab[2] - ac[2] * ab[1];
                let cy = ac[2] * ab[0] - ac[0] * ab[2];
                let cz = ac[0] * ab[1] - ac[1] * ab[0];
                let cross_sq = cx * cx + cy * cy + cz * cz;
                cross_sq <= r * r * len_sq
            }
            Self::Cylinder {
                base_mm,
                radius_mm,
                height_mm,
            } => {
                // Clip segment to vertical Y slab [y_lo, y_hi], then test 2D XZ segment vs circle.
                let y_lo = i64::from(base_mm[1]) - inflate_mm;
                let y_hi = i64::from(base_mm[1]) + i64::from(height_mm) + inflate_mm;
                let dy = b[1] - a[1];
                // Rational parameter t in [t0_num / t0_den, t1_num / t1_den] within [0, 1].
                let (mut t0_n, mut t0_d): (i128, i128) = (0, 1);
                let (mut t1_n, mut t1_d): (i128, i128) = (1, 1);
                if dy == 0 {
                    if a[1] < y_lo || a[1] > y_hi {
                        return false;
                    }
                } else if dy > 0 {
                    let ady = i128::from(dy);
                    let n0 = i128::from(y_lo - a[1]);
                    let n1 = i128::from(y_hi - a[1]);
                    if n0 > 0 {
                        t0_n = n0;
                        t0_d = ady;
                    }
                    if n1 < ady {
                        t1_n = n1;
                        t1_d = ady;
                    }
                } else {
                    let ady = i128::from(-dy);
                    let n0 = i128::from(a[1] - y_hi);
                    let n1 = i128::from(a[1] - y_lo);
                    if n0 > 0 {
                        t0_n = n0;
                        t0_d = ady;
                    }
                    if n1 < ady {
                        t1_n = n1;
                        t1_d = ady;
                    }
                }
                if t0_n * t1_d > t1_n * t0_d || t1_n < 0 || t0_n > t0_d {
                    return false;
                }
                // Clipped XZ endpoints in exact integer coordinates (rounded conservatively inside
                // the 1 mm tolerance via integer floor/ceil).
                let dx = i128::from(b[0] - a[0]);
                let dz = i128::from(b[2] - a[2]);
                let p0 = [
                    i128::from(a[0]) + (dx * t0_n) / t0_d,
                    i128::from(a[2]) + (dz * t0_n) / t0_d,
                ];
                let p1 = [
                    i128::from(a[0]) + (dx * t1_n) / t1_d,
                    i128::from(a[2]) + (dz * t1_n) / t1_d,
                ];
                let c = [i128::from(base_mm[0]), i128::from(base_mm[2])];
                let r = i128::from(i64::from(radius_mm) + inflate_mm);
                let r2 = r * r;
                // Endpoints of clipped segment.
                for p in [p0, p1] {
                    let ex = p[0] - c[0];
                    let ez = p[1] - c[1];
                    if ex * ex + ez * ez <= r2 {
                        return true;
                    }
                }
                // Closest interior point on 2D segment p0..p1 to c.
                let s = [p1[0] - p0[0], p1[1] - p0[1]];
                let len_sq = s[0] * s[0] + s[1] * s[1];
                if len_sq == 0 {
                    return false;
                }
                let q = [c[0] - p0[0], c[1] - p0[1]];
                let proj = q[0] * s[0] + q[1] * s[1];
                if proj <= 0 || proj >= len_sq {
                    return false;
                }
                let cross = q[0] * s[1] - q[1] * s[0];
                cross * cross <= r2 * len_sq
            }
        }
    }
}

/// Exact integer rational slab test: whether segment `a..b` intersects AABB `[lo, hi]`.
fn segment_intersects_aabb(a: [i64; 3], b: [i64; 3], lo: [i64; 3], hi: [i64; 3]) -> bool {
    let mut tmin_n: i128 = 0;
    let mut tmin_d: i128 = 1;
    let mut tmax_n: i128 = 1;
    let mut tmax_d: i128 = 1;

    for axis in 0..3 {
        let d = b[axis] - a[axis];
        if d == 0 {
            if a[axis] < lo[axis] || a[axis] > hi[axis] {
                return false;
            }
            continue;
        }
        let (n_lo, n_hi, den) = if d > 0 {
            (
                i128::from(lo[axis] - a[axis]),
                i128::from(hi[axis] - a[axis]),
                i128::from(d),
            )
        } else {
            (
                i128::from(a[axis] - hi[axis]),
                i128::from(a[axis] - lo[axis]),
                i128::from(-d),
            )
        };
        // tmin = max(tmin, n_lo / den)
        if n_lo * tmin_d > tmin_n * den {
            tmin_n = n_lo;
            tmin_d = den;
        }
        // tmax = min(tmax, n_hi / den)
        if n_hi * tmax_d < tmax_n * den {
            tmax_n = n_hi;
            tmax_d = den;
        }
        if tmin_n * tmax_d > tmax_n * tmin_d {
            return false;
        }
    }
    true
}

/// Cost weights by octree node size (in permille, `1000 = 1.0x`), making open sky cheaper than
/// narrow obstacle-adjacent corridors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightCostParams {
    /// Travel cost multiplier per millimeter in permille, indexed by `size_log2` (`0` = 1×1×1
    /// fine voxel, `1` = 2³, `2` = 4³ brick, `3` = 8³, `4` = 16³, `5` = 32³, `6` = 64³ open sky).
    /// Must be non-increasing or at least `>= 100`; default makes open sky cheapest (`1000`) and
    /// fine voxels near geometry most expensive (`1400`).
    pub size_cost_permille: [u32; 7],
}

impl Default for FlightCostParams {
    fn default() -> Self {
        Self {
            size_cost_permille: [1400, 1300, 1200, 1100, 1050, 1000, 1000],
        }
    }
}

impl FlightCostParams {
    /// Uniform 1.0× cost regardless of clearance (shortest pure Euclidean path).
    pub const fn uniform() -> Self {
        Self {
            size_cost_permille: [1000; 7],
        }
    }

    /// Validates that every entry is positive (`100..=100_000`).
    pub fn validate(&self) -> Result<(), FlightQueryError> {
        if self
            .size_cost_permille
            .iter()
            .any(|&c| !(100..=100_000).contains(&c))
        {
            return Err(FlightQueryError::InvalidInput(
                "size_cost_permille entries must be within 100..=100000",
            ));
        }
        Ok(())
    }

    /// Cost multiplier for a node of edge length `1 << size_log2` voxels.
    #[inline]
    pub const fn permille_for(&self, size_log2: u8) -> u32 {
        let idx = if size_log2 < 7 { size_log2 as usize } else { 6 };
        self.size_cost_permille[idx]
    }

    /// Minimum multiplier across all sizes (keeps Euclidean A* heuristic strictly admissible).
    #[inline]
    pub fn min_permille(&self) -> u32 {
        let mut m = u32::MAX;
        for &c in &self.size_cost_permille {
            if c < m {
                m = c;
            }
        }
        m
    }
}

/// Constraints and budget for one flight path query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightConstraints {
    /// Minimum allowed altitude (world Y in millimeters), if bounded below.
    pub min_altitude_mm: Option<i32>,
    /// Maximum allowed altitude / ceiling (world Y in millimeters), if bounded above.
    pub max_altitude_mm: Option<i32>,
    /// Forbidden 3D volumes (inflated by the octree's `agent_radius_mm`).
    pub no_fly: Vec<NoFlyVolume>,
    /// Maximum radius in millimeters to search when start or goal is occupied or constrained.
    pub snap_radius_mm: i32,
    /// Hard cap on node expansions before returning [`FlightQueryError::BudgetExceeded`].
    pub max_expansions: u32,
    /// Cost multipliers by octree node size.
    pub cost: FlightCostParams,
    /// Run post-search string pulling and clearance-preserving corner smoothing.
    pub smooth: bool,
    /// Number of corner-smoothing passes (`0..=8`; default 2).
    pub smooth_iterations: u8,
}

impl Default for FlightConstraints {
    fn default() -> Self {
        Self {
            min_altitude_mm: None,
            max_altitude_mm: None,
            no_fly: Vec::new(),
            snap_radius_mm: FLIGHT_SNAP_RADIUS_DEFAULT_MM,
            max_expansions: FLIGHT_MAX_EXPANSIONS_DEFAULT,
            cost: FlightCostParams::default(),
            smooth: true,
            smooth_iterations: 2,
        }
    }
}

impl FlightConstraints {
    /// Validates every constraint field and returns normalized no-fly volumes in place.
    pub fn validated(&self) -> Result<Self, FlightQueryError> {
        if let (Some(lo), Some(hi)) = (self.min_altitude_mm, self.max_altitude_mm)
            && lo > hi
        {
            return Err(FlightQueryError::InvalidInput(
                "min_altitude_mm must not exceed max_altitude_mm",
            ));
        }
        if self.no_fly.len() > FLIGHT_MAX_NO_FLY_VOLUMES {
            return Err(FlightQueryError::InvalidInput(
                "no_fly exceeds FLIGHT_MAX_NO_FLY_VOLUMES",
            ));
        }
        if self.snap_radius_mm < 0 {
            return Err(FlightQueryError::InvalidInput(
                "snap_radius_mm must be non-negative",
            ));
        }
        if self.max_expansions == 0 {
            return Err(FlightQueryError::InvalidInput("max_expansions must be positive"));
        }
        if self.smooth_iterations > FLIGHT_MAX_SMOOTH_ITERATIONS {
            return Err(FlightQueryError::InvalidInput(
                "smooth_iterations exceeds FLIGHT_MAX_SMOOTH_ITERATIONS",
            ));
        }
        self.cost.validate()?;
        let mut normalized = Vec::with_capacity(self.no_fly.len());
        for v in &self.no_fly {
            normalized.push(v.validated()?);
        }
        Ok(Self {
            no_fly: normalized,
            ..*self
        })
    }

    /// Whether any dynamic altitude or no-fly constraint is active.
    #[inline]
    fn has_spatial_constraints(&self) -> bool {
        self.min_altitude_mm.is_some() || self.max_altitude_mm.is_some() || !self.no_fly.is_empty()
    }

    /// Whether point `p` (millimeters) satisfies altitude band and all no-fly volumes.
    fn point_allowed(&self, p: [i64; 3], inflate_mm: i64) -> bool {
        if let Some(lo) = self.min_altitude_mm
            && p[1] < i64::from(lo)
        {
            return false;
        }
        if let Some(hi) = self.max_altitude_mm
            && p[1] > i64::from(hi)
        {
            return false;
        }
        for vol in &self.no_fly {
            if vol.contains_point(p, inflate_mm) {
                return false;
            }
        }
        true
    }

    /// Whether segment `a..b` satisfies altitude band and misses every inflated no-fly volume.
    fn segment_allowed(&self, a: [i64; 3], b: [i64; 3], inflate_mm: i64) -> bool {
        if let Some(lo) = self.min_altitude_mm {
            let lo = i64::from(lo);
            if a[1] < lo || b[1] < lo {
                return false;
            }
        }
        if let Some(hi) = self.max_altitude_mm {
            let hi = i64::from(hi);
            if a[1] > hi || b[1] > hi {
                return false;
            }
        }
        for vol in &self.no_fly {
            if vol.intersects_segment(a, b, inflate_mm) {
                return false;
            }
        }
        true
    }

    /// Classifies axis-aligned node box `[lo, hi]` against altitude band and no-fly volumes.
    fn classify_box(&self, lo: [i64; 3], hi: [i64; 3], inflate_mm: i64) -> BoxClass {
        let mut partial = false;
        if let Some(min_y) = self.min_altitude_mm {
            let min_y = i64::from(min_y);
            if hi[1] < min_y {
                return BoxClass::Blocked;
            }
            if lo[1] < min_y {
                partial = true;
            }
        }
        if let Some(max_y) = self.max_altitude_mm {
            let max_y = i64::from(max_y);
            if lo[1] > max_y {
                return BoxClass::Blocked;
            }
            if hi[1] > max_y {
                partial = true;
            }
        }
        for vol in &self.no_fly {
            match vol.classify_box(lo, hi, inflate_mm) {
                BoxClass::Blocked => return BoxClass::Blocked,
                BoxClass::Partial => partial = true,
                BoxClass::Clear => {}
            }
        }
        if partial {
            BoxClass::Partial
        } else {
            BoxClass::Clear
        }
    }
}

/// Why a flight path query failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FlightQueryError {
    /// The octree has no loaded tiles.
    #[error("flight octree has no loaded tiles")]
    EmptyOctree,
    /// Invalid query constraints or coordinates.
    #[error("invalid flight query input: {0}")]
    InvalidInput(&'static str),
    /// No free constraint-valid voxel found within `snap_radius_mm` of the start point.
    #[error("flight start point is blocked and no free voxel lies within snap_radius_mm")]
    StartBlocked,
    /// No free constraint-valid voxel found within `snap_radius_mm` of the goal point.
    #[error("flight goal point is blocked and no free voxel lies within snap_radius_mm")]
    GoalBlocked,
    /// No navigable route connects start and goal under the active constraints.
    #[error("no navigable 3D flight path exists between start and goal")]
    NoPath,
    /// The search exhausted [`FlightConstraints::max_expansions`] before reaching the goal.
    #[error("flight path query exceeded expansion budget")]
    BudgetExceeded,
}

impl FlightQueryError {
    /// Stable lowercase reason code for the agent protocol.
    pub fn code(&self) -> &'static str {
        match self {
            Self::EmptyOctree => "nav_flight_empty",
            Self::InvalidInput(_) => "nav_flight_invalid_query",
            Self::StartBlocked => "nav_flight_start_blocked",
            Self::GoalBlocked => "nav_flight_goal_blocked",
            Self::NoPath => "nav_flight_no_path",
            Self::BudgetExceeded => "nav_flight_budget_exceeded",
        }
    }
}

/// Planned 3D flight path in exact integer millimeters.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FlightPath {
    /// Ordered 3D waypoints `[x, y, z]` in integer millimeters (start to goal).
    pub waypoints_mm: Vec<[i32; 3]>,
    /// Total node-size-weighted cost (millimeters × permille).
    pub cost: u64,
    /// Total geometric Euclidean length in millimeters.
    pub length_mm: u64,
    /// Octree nodes expanded during search.
    pub expansions: u32,
    /// Whether the start point was snapped to a nearby free voxel.
    pub snapped_start: bool,
    /// Whether the goal point was snapped to a nearby free voxel.
    pub snapped_goal: bool,
}

impl FlightPath {
    /// Deterministic 64-bit FNV-1a digest of this path (bit-identical across threads and CPUs).
    pub fn digest(&self) -> u64 {
        let mut h = Fnv64::new();
        h.u32(FLIGHT_NAV_BITS_VERSION);
        h.u64(self.cost);
        h.u64(self.length_mm);
        h.u32(self.expansions);
        h.u8(u8::from(self.snapped_start));
        h.u8(u8::from(self.snapped_goal));
        h.u64(self.waypoints_mm.len() as u64);
        for w in &self.waypoints_mm {
            h.i32(w[0]);
            h.i32(w[1]);
            h.i32(w[2]);
        }
        h.finish()
    }
}

/// Outcome of one budgeted [`FlightPathJob::step`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlightJobStatus {
    /// Search is still running; call `step` again on the next frame.
    InProgress {
        /// Total expansions performed so far across all steps.
        expansions_done: u32,
    },
    /// Search completed with a valid path.
    Complete(FlightPath),
    /// Search terminated with an error (unreachable or exceeded `max_expansions`).
    Failed(FlightQueryError),
}

/// Exact floor of the Euclidean distance in millimeters, including opposite `i32` extremes.
#[inline]
pub(crate) fn dist3_mm(a: [i32; 3], b: [i32; 3]) -> u64 {
    let dx = i64::from(b[0]) - i64::from(a[0]);
    let dy = i64::from(b[1]) - i64::from(a[1]);
    let dz = i64::from(b[2]) - i64::from(a[2]);
    let sq = (i128::from(dx) * i128::from(dx))
        + (i128::from(dy) * i128::from(dy))
        + (i128::from(dz) * i128::from(dz));
    if let Ok(small) = u64::try_from(sq) {
        small.isqrt()
    } else {
        (sq as u128).isqrt() as u64
    }
}

/// Result of tracing a straight segment through the octree via hierarchical supercover 3D DDA.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SegmentTrace {
    dist_mm: u64,
    weighted_cost: u64,
}

/// Deterministic open-addressing map `u64 -> u32` with O(1) generation-stamp clearing.
/// Never iterated; lookup-only so hash distribution cannot affect search order.
#[derive(Debug, Clone)]
struct SlotTable {
    keys: Vec<u64>,
    vals: Vec<u32>,
    gens: Vec<u32>,
    generation: u32,
    len: usize,
}

impl Default for SlotTable {
    fn default() -> Self {
        Self::with_capacity(1024)
    }
}

impl SlotTable {
    fn with_capacity(min_cap: usize) -> Self {
        let cap = min_cap.next_power_of_two().max(64);
        Self {
            keys: vec![0; cap],
            vals: vec![0; cap],
            gens: vec![0; cap],
            generation: 1,
            len: 0,
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.gens.fill(0);
            self.generation = 1;
        }
    }

    #[inline]
    fn mix(mut x: u64) -> usize {
        x ^= x >> 30;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        x as usize
    }

    #[inline]
    fn get(&self, key: u64) -> Option<u32> {
        let mask = self.keys.len() - 1;
        let mut idx = Self::mix(key) & mask;
        loop {
            if self.gens[idx] != self.generation {
                return None;
            }
            if self.keys[idx] == key {
                return Some(self.vals[idx]);
            }
            idx = (idx + 1) & mask;
        }
    }

    fn insert(&mut self, key: u64, val: u32) {
        if (self.len + 1) * 10 >= self.keys.len() * 7 {
            self.grow();
        }
        let mask = self.keys.len() - 1;
        let mut idx = Self::mix(key) & mask;
        loop {
            if self.gens[idx] != self.generation {
                self.keys[idx] = key;
                self.vals[idx] = val;
                self.gens[idx] = self.generation;
                self.len += 1;
                return;
            }
            if self.keys[idx] == key {
                self.vals[idx] = val;
                return;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let new_cap = self.keys.len() * 2;
        let old_keys = std::mem::replace(&mut self.keys, vec![0; new_cap]);
        let old_vals = std::mem::replace(&mut self.vals, vec![0; new_cap]);
        let old_gens = std::mem::replace(&mut self.gens, vec![0; new_cap]);
        let cur_gen = self.generation;
        self.generation = 1;
        self.len = 0;
        let mask = new_cap - 1;
        for ((&key, &val), &g) in old_keys.iter().zip(&old_vals).zip(&old_gens) {
            if g == cur_gen {
                let mut idx = Self::mix(key) & mask;
                while self.gens[idx] == 1 {
                    idx = (idx + 1) & mask;
                }
                self.keys[idx] = key;
                self.vals[idx] = val;
                self.gens[idx] = 1;
                self.len += 1;
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NodeState {
    id: FlightNodeId,
    /// Octree node index inside `id.tile_slot()`, or `u32::MAX` for virtual subdivided nodes.
    node_idx: u32,
    /// World millimeter representative point inside this node.
    point_mm: [i32; 3],
    g: u64,
    parent: u32,
    /// True when `parent` is directly face-adjacent and connected via shared face portal fallback
    /// rather than direct center-to-center line of sight.
    via_portal: bool,
    closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct OpenEntry {
    f: u64,
    h: u64,
    canonical: (i32, i32, i32, u8),
    state_idx: u32,
}

#[derive(Debug, Clone, Copy)]
struct NeighborEntry {
    id: FlightNodeId,
    node_idx: u32,
}

/// Reusable search buffers for zero-allocation steady-state flight path queries.
#[derive(Debug, Clone, Default)]
pub struct FlightScratch {
    table: SlotTable,
    states: Vec<NodeState>,
    open: BinaryHeap<Reverse<OpenEntry>>,
    neighbors: Vec<NeighborEntry>,
    /// Nodes refused because no closed neighbor could reach them when they were popped.
    refused: Vec<u32>,
    /// The open list ran dry once and [`Self::reopen_refused`] put `refused` back.
    reopened: bool,
    #[cfg(test)]
    pub(super) neighbor_scans: u32,
    /// Reusable stack for descending subdivided neighbor faces.
    face_stack: Vec<(u32, u32)>,
    /// Reusable stack for virtual constraint subdivision `(tile_slot, size_log2, vx, vy, vz)`.
    virt_stack: Vec<(u32, u8, u8, u8, u8)>,
    /// Reusable waypoint scratch for path reconstruction and smoothing.
    raw_points: Vec<[i32; 3]>,
    pulled_points: Vec<[i32; 3]>,
    smooth_points: Vec<[i32; 3]>,
}

impl FlightScratch {
    /// Preallocates internal search buffers so steady-state queries perform zero heap allocations.
    pub fn with_capacity(nodes: usize) -> Self {
        let cap = nodes.max(256);
        Self {
            table: SlotTable::with_capacity(cap * 2),
            states: Vec::with_capacity(cap),
            open: BinaryHeap::with_capacity(cap),
            neighbors: Vec::with_capacity(64),
            refused: Vec::with_capacity(64),
            reopened: false,
            #[cfg(test)]
            neighbor_scans: 0,
            face_stack: Vec::with_capacity(64),
            virt_stack: Vec::with_capacity(64),
            raw_points: Vec::with_capacity(128),
            pulled_points: Vec::with_capacity(128),
            smooth_points: Vec::with_capacity(128),
        }
    }

    fn reset(&mut self) {
        self.table.clear();
        self.states.clear();
        self.open.clear();
        self.neighbors.clear();
        self.refused.clear();
        self.reopened = false;
        #[cfg(test)]
        {
            self.neighbor_scans = 0;
        }
        self.face_stack.clear();
        self.virt_stack.clear();
        self.raw_points.clear();
        self.pulled_points.clear();
        self.smooth_points.clear();
    }

    /// Offer every refused node again once the open list has run dry. Returns false when there is none, or
    /// when this search already did it.
    ///
    /// A refused node keeps the optimistic cost of the straight line that turned out blocked, and a real
    /// detour never beats that cost, so the first pass cannot reach the node a second time. Dropping the
    /// cost lets each neighbor offer the node anew. Doing it only for a search that would otherwise answer
    /// [`FlightQueryError::NoPath`] keeps every path the first pass finds bit for bit.
    fn reopen_refused(&mut self, octree: &FlightOctree, goal_mm: [i32; 3], min_permille: u64) -> bool {
        if self.reopened {
            return false;
        }
        self.reopened = true;
        for &idx in &self.refused {
            let state = &mut self.states[idx as usize];
            if state.closed {
                continue;
            }
            state.g = u64::MAX;
            let h = dist3_mm(state.point_mm, goal_mm).saturating_mul(min_permille);
            self.open.push(Reverse(OpenEntry {
                f: h,
                h,
                canonical: octree.canonical_key(state.id),
                state_idx: idx,
            }));
        }
        !self.open.is_empty()
    }
}

/// Resumable, time-sliced 3D flight path search job (ADR-17305).
///
/// Stepping a job across multiple frames with any positive expansion budget produces the exact
/// same bit-identical [`FlightPath`] as running [`FlightOctree::find_path`] in one shot.
#[derive(Debug, Clone)]
pub struct FlightPathJob {
    octree_revision: u64,
    snapshot: Arc<()>,
    start_mm: [i32; 3],
    goal_mm: [i32; 3],
    goal_node: FlightNodeId,
    snapped_start: bool,
    snapped_goal: bool,
    constraints: FlightConstraints,
    min_permille: u64,
    expansions: u32,
    done: bool,
    scratch: FlightScratch,
}

impl FlightPathJob {
    /// Initializes a time-sliced path job from `start_mm` to `goal_mm` without running expansions
    /// yet (only validates inputs and snaps endpoints to free constraint-valid voxels).
    pub fn start(
        octree: &FlightOctree,
        start_mm: [i32; 3],
        goal_mm: [i32; 3],
        constraints: FlightConstraints,
    ) -> Result<Self, FlightQueryError> {
        Self::new_into(octree, start_mm, goal_mm, constraints, FlightScratch::default())
    }

    /// Initializes a job directly reusing caller-owned `scratch` (preferred for pooled queues). On an error
    /// `scratch` is dropped, use [`Self::start_reusing`] to keep it.
    pub fn new_into(
        octree: &FlightOctree,
        start_mm: [i32; 3],
        goal_mm: [i32; 3],
        constraints: FlightConstraints,
        mut scratch: FlightScratch,
    ) -> Result<Self, FlightQueryError> {
        Self::start_reusing(octree, start_mm, goal_mm, constraints, &mut scratch)
    }

    /// Like [`Self::new_into`], but takes the buffers out of `scratch` only when the job starts. On an error
    /// the caller still holds its warm buffers.
    pub fn start_reusing(
        octree: &FlightOctree,
        start_mm: [i32; 3],
        goal_mm: [i32; 3],
        constraints: FlightConstraints,
        scratch: &mut FlightScratch,
    ) -> Result<Self, FlightQueryError> {
        if octree.tile_count() == 0 {
            return Err(FlightQueryError::EmptyOctree);
        }
        let constraints = constraints.validated()?;
        let (start_node, start_node_idx, snapped_start_mm, snapped_start) =
            snap_endpoint(octree, start_mm, &constraints).ok_or(FlightQueryError::StartBlocked)?;
        let (goal_node, _goal_node_idx, snapped_goal_mm, snapped_goal) =
            snap_endpoint(octree, goal_mm, &constraints).ok_or(FlightQueryError::GoalBlocked)?;

        scratch.reset();
        let min_permille = u64::from(constraints.cost.min_permille());
        let h0 = dist3_mm(snapped_start_mm, snapped_goal_mm).saturating_mul(min_permille);
        scratch.states.push(NodeState {
            id: start_node,
            node_idx: start_node_idx,
            point_mm: snapped_start_mm,
            g: 0,
            parent: 0,
            via_portal: false,
            closed: false,
        });
        scratch.table.insert(start_node.0, 0);
        scratch.open.push(Reverse(OpenEntry {
            f: h0,
            h: h0,
            canonical: octree.canonical_key(start_node),
            state_idx: 0,
        }));

        Ok(Self {
            octree_revision: octree.revision(),
            snapshot: Arc::clone(&octree.snapshot),
            start_mm: snapped_start_mm,
            goal_mm: snapped_goal_mm,
            goal_node,
            snapped_start,
            snapped_goal,
            constraints,
            min_permille,
            expansions: 0,
            done: false,
            scratch: std::mem::take(scratch),
        })
    }

    /// Octree revision this job was initialized against.
    #[inline]
    pub const fn octree_revision(&self) -> u64 {
        self.octree_revision
    }

    /// Expansions performed so far.
    #[inline]
    pub const fn expansions(&self) -> u32 {
        self.expansions
    }

    /// Consumes the job and returns its internal [`FlightScratch`] for reuse without reallocation.
    pub fn into_scratch(self) -> FlightScratch {
        self.scratch
    }

    /// Advances the search by up to `budget_expansions` node expansions. A budget of 0 does no work and
    /// leaves the job in progress.
    /// Restart the job after replacing or editing the octree. Stale jobs fail with
    /// [`FlightQueryError::InvalidInput`] before using saved tile and node indices.
    pub fn step(&mut self, octree: &FlightOctree, budget_expansions: u32) -> FlightJobStatus {
        let _span = tracing::trace_span!(
            "det_flight_job_step",
            budget = budget_expansions,
            done_so_far = self.expansions
        )
        .entered();
        if self.done {
            return FlightJobStatus::Failed(FlightQueryError::NoPath);
        }
        if octree.tile_count() == 0 {
            self.done = true;
            return FlightJobStatus::Failed(FlightQueryError::EmptyOctree);
        }
        if !Arc::ptr_eq(&self.snapshot, &octree.snapshot) {
            self.done = true;
            return FlightJobStatus::Failed(FlightQueryError::InvalidInput(
                "flight octree changed during search, restart the job",
            ));
        }
        if budget_expansions == 0 {
            return FlightJobStatus::InProgress {
                expansions_done: self.expansions,
            };
        }
        let res = step_search(
            octree,
            self.start_mm,
            self.goal_mm,
            self.goal_node,
            self.snapped_start,
            self.snapped_goal,
            &self.constraints,
            self.min_permille,
            &mut self.expansions,
            budget_expansions,
            &mut self.scratch,
        );
        if matches!(res, FlightJobStatus::Complete(_) | FlightJobStatus::Failed(_)) {
            self.done = true;
        }
        res
    }
}

impl FlightOctree {
    /// Creates a resumable time-sliced [`FlightPathJob`] from `start_mm` to `goal_mm`.
    pub fn start_path_job(
        &self,
        start_mm: [i32; 3],
        goal_mm: [i32; 3],
        constraints: FlightConstraints,
    ) -> Result<FlightPathJob, FlightQueryError> {
        FlightPathJob::new_into(self, start_mm, goal_mm, constraints, FlightScratch::default())
    }

    /// Creates a resumable [`FlightPathJob`] reusing an existing [`FlightScratch`].
    pub fn start_path_job_with_scratch(
        &self,
        start_mm: [i32; 3],
        goal_mm: [i32; 3],
        constraints: FlightConstraints,
        scratch: FlightScratch,
    ) -> Result<FlightPathJob, FlightQueryError> {
        FlightPathJob::new_into(self, start_mm, goal_mm, constraints, scratch)
    }

    /// Plans a complete any-angle 3D flight path from `start_mm` to `goal_mm` in one call,
    /// reusing `scratch` (zero allocations once warm).
    pub fn find_path(
        &self,
        start_mm: [i32; 3],
        goal_mm: [i32; 3],
        constraints: &FlightConstraints,
        scratch: &mut FlightScratch,
    ) -> Result<FlightPath, FlightQueryError> {
        let _span = tracing::trace_span!("det_flight_find_path").entered();
        if self.tile_count() == 0 {
            return Err(FlightQueryError::EmptyOctree);
        }
        let constraints = constraints.validated()?;
        let (start_node, start_node_idx, snapped_start_mm, snapped_start) =
            snap_endpoint(self, start_mm, &constraints).ok_or(FlightQueryError::StartBlocked)?;
        let (goal_node, _goal_node_idx, snapped_goal_mm, snapped_goal) =
            snap_endpoint(self, goal_mm, &constraints).ok_or(FlightQueryError::GoalBlocked)?;

        scratch.reset();
        let min_permille = u64::from(constraints.cost.min_permille());
        let h0 = dist3_mm(snapped_start_mm, snapped_goal_mm).saturating_mul(min_permille);
        scratch.states.push(NodeState {
            id: start_node,
            node_idx: start_node_idx,
            point_mm: snapped_start_mm,
            g: 0,
            parent: 0,
            via_portal: false,
            closed: false,
        });
        scratch.table.insert(start_node.0, 0);
        scratch.open.push(Reverse(OpenEntry {
            f: h0,
            h: h0,
            canonical: self.canonical_key(start_node),
            state_idx: 0,
        }));

        let mut expansions = 0u32;
        match step_search(
            self,
            snapped_start_mm,
            snapped_goal_mm,
            goal_node,
            snapped_start,
            snapped_goal,
            &constraints,
            min_permille,
            &mut expansions,
            constraints.max_expansions,
            scratch,
        ) {
            FlightJobStatus::Complete(path) => Ok(path),
            FlightJobStatus::Failed(err) => Err(err),
            FlightJobStatus::InProgress { .. } => Err(FlightQueryError::BudgetExceeded),
        }
    }

    /// Verifies exact line-of-sight clearance between `a_mm` and `b_mm` under `constraints`.
    /// Returns `true` only when every voxel intersected by the supercover 3D DDA ray is free
    /// (at the octree's inflated agent radius) and every point on the segment obeys altitude and
    /// no-fly constraints.
    pub fn has_line_of_sight(&self, a_mm: [i32; 3], b_mm: [i32; 3], constraints: &FlightConstraints) -> bool {
        let Ok(c) = constraints.validated() else {
            return false;
        };
        trace_segment(self, a_mm, b_mm, &c).is_some()
    }
}

/// Core resumable Lazy Theta* loop shared identically by one-shot `find_path` and `FlightPathJob`.
#[allow(clippy::too_many_arguments)]
fn step_search(
    octree: &FlightOctree,
    start_mm: [i32; 3],
    goal_mm: [i32; 3],
    goal_node: FlightNodeId,
    snapped_start: bool,
    snapped_goal: bool,
    constraints: &FlightConstraints,
    min_permille: u64,
    expansions: &mut u32,
    budget: u32,
    scratch: &mut FlightScratch,
) -> FlightJobStatus {
    let mut step_count = 0u32;
    let mut goal_check_point_done = false;

    loop {
        let Some(Reverse(top)) = scratch.open.pop() else {
            if scratch.reopen_refused(octree, goal_mm, min_permille) {
                continue;
            }
            break;
        };
        let s_idx = top.state_idx;
        if scratch.states[s_idx as usize].closed {
            continue;
        }

        // Lazy Theta* `SetVertex(s)`: validate deferred line of sight from `parent(s)` to `s`.
        let s_id = scratch.states[s_idx as usize].id;
        let s_node_idx = scratch.states[s_idx as usize].node_idx;
        let s_point = if s_id == goal_node {
            goal_check_point_done = true;
            goal_mm
        } else {
            scratch.states[s_idx as usize].point_mm
        };
        scratch.states[s_idx as usize].point_mm = s_point;

        let mut neighbors_ready = false;
        let p_idx = scratch.states[s_idx as usize].parent;
        if p_idx != s_idx {
            let p_state = scratch.states[p_idx as usize];
            let direct = trace_segment(octree, p_state.point_mm, s_point, constraints);
            let mut best_g = u64::MAX;
            let mut best_parent = p_idx;
            let mut best_via_portal = false;

            if let Some(tr) = direct {
                best_g = p_state.g.saturating_add(tr.weighted_cost);
            }

            // Re-evaluate against closed neighbors whenever LOS failed OR when actual weighted
            // cost exceeded the optimistic estimate pushed to the open queue.
            let need_fallback = best_g == u64::MAX || best_g > scratch.states[s_idx as usize].g;
            if need_fallback {
                collect_neighbors(octree, s_id, s_node_idx, constraints, scratch);
                neighbors_ready = true;
                for i in 0..scratch.neighbors.len() {
                    let nb = scratch.neighbors[i];
                    let Some(c_idx) = scratch.table.get(nb.id.0) else {
                        continue;
                    };
                    let c_state = scratch.states[c_idx as usize];
                    if !c_state.closed || (c_idx == p_idx && direct.is_some()) {
                        continue;
                    }
                    // Each integer segment length bounds every component difference.
                    // The same lower bound holds for both legs through a portal together.
                    if best_g != u64::MAX {
                        let delta = c_state.point_mm[0]
                            .abs_diff(s_point[0])
                            .max(c_state.point_mm[1].abs_diff(s_point[1]))
                            .max(c_state.point_mm[2].abs_diff(s_point[2]));
                        if c_state.g.saturating_add(u64::from(delta) * min_permille) >= best_g {
                            continue;
                        }
                    }
                    if let Some(tr) = trace_segment(octree, c_state.point_mm, s_point, constraints) {
                        let cand_g = c_state.g.saturating_add(tr.weighted_cost);
                        if cand_g < best_g {
                            best_g = cand_g;
                            best_parent = c_idx;
                            best_via_portal = false;
                        }
                    } else if let Some(portal_pt) = shared_portal_point(octree, c_state.id, s_id, constraints)
                        && let Some(t1) = trace_segment(octree, c_state.point_mm, portal_pt, constraints)
                        && let Some(t2) = trace_segment(octree, portal_pt, s_point, constraints)
                    {
                        let cand_g = c_state
                            .g
                            .saturating_add(t1.weighted_cost)
                            .saturating_add(t2.weighted_cost);
                        if cand_g < best_g {
                            best_g = cand_g;
                            best_parent = c_idx;
                            best_via_portal = true;
                        }
                    }
                }
            }

            if best_g == u64::MAX {
                // Node has no valid LOS from any closed neighbor (can occur around sharp dynamic
                // no-fly corners); skip without closing so another path may still reach it.
                if scratch.reopened {
                    scratch.states[s_idx as usize].g = u64::MAX;
                } else {
                    scratch.refused.push(s_idx);
                }
                continue;
            }
            scratch.states[s_idx as usize].g = best_g;
            scratch.states[s_idx as usize].parent = best_parent;
            scratch.states[s_idx as usize].via_portal = best_via_portal;
        }

        scratch.states[s_idx as usize].closed = true;
        *expansions = expansions.saturating_add(1);
        step_count += 1;

        if s_id == goal_node && goal_check_point_done {
            let path = finalize_path(
                octree,
                s_idx,
                start_mm,
                goal_mm,
                *expansions,
                snapped_start,
                snapped_goal,
                constraints,
                scratch,
            );
            return FlightJobStatus::Complete(path);
        }

        if *expansions >= constraints.max_expansions {
            return FlightJobStatus::Failed(FlightQueryError::BudgetExceeded);
        }

        // Closing a state changes no geometry. Reuse the exact face order from SetVertex.
        if !neighbors_ready {
            collect_neighbors(octree, s_id, s_node_idx, constraints, scratch);
        }

        let s_parent = scratch.states[s_idx as usize].parent;
        let s_parent_state = scratch.states[s_parent as usize];
        let s_g = scratch.states[s_idx as usize].g;

        for i in 0..scratch.neighbors.len() {
            let nb = scratch.neighbors[i];
            let existing = scratch.table.get(nb.id.0);
            let nb_point = match existing {
                Some(idx) => {
                    let state = &scratch.states[idx as usize];
                    if state.closed {
                        continue;
                    }
                    state.point_mm
                }
                None if nb.id == goal_node => goal_mm,
                None => representative_point_mm(octree, nb.id, constraints),
            };

            // Lazy Theta* optimistic update: try connecting from `parent(s)` directly.
            let nb_permille = u64::from(constraints.cost.permille_for(nb.id.size_log2()));
            let p_permille = u64::from(constraints.cost.permille_for(s_parent_state.id.size_log2()));
            let opt_permille = nb_permille.min(p_permille);
            let opt_g = s_parent_state
                .g
                .saturating_add(dist3_mm(s_parent_state.point_mm, nb_point).saturating_mul(opt_permille));

            // Also compare against direct step from `s` so we never prefer a worse parent.
            let s_permille = u64::from(constraints.cost.permille_for(s_id.size_log2()));
            let step_g =
                s_g.saturating_add(dist3_mm(s_point, nb_point).saturating_mul(nb_permille.min(s_permille)));

            let (cand_g, cand_parent) = if opt_g <= step_g {
                (opt_g, s_parent)
            } else {
                (step_g, s_idx)
            };

            let state_idx = match existing {
                Some(idx) => {
                    if cand_g >= scratch.states[idx as usize].g {
                        continue;
                    }
                    let st = &mut scratch.states[idx as usize];
                    st.g = cand_g;
                    st.parent = cand_parent;
                    st.via_portal = false;
                    idx
                }
                None => {
                    let idx = scratch.states.len() as u32;
                    scratch.states.push(NodeState {
                        id: nb.id,
                        node_idx: nb.node_idx,
                        point_mm: nb_point,
                        g: cand_g,
                        parent: cand_parent,
                        via_portal: false,
                        closed: false,
                    });
                    scratch.table.insert(nb.id.0, idx);
                    idx
                }
            };

            let h = dist3_mm(nb_point, goal_mm).saturating_mul(min_permille);
            // Keep the admissible distance estimate separate from open-list ordering. When
            // tight clearance costs extra, look ahead by one tile before refining below a
            // 4³ brick. Taper at the goal so fine final approaches remain competitive.
            let priority = if u64::from(constraints.cost.permille_for(0)) > min_permille {
                let refinement = if nb.id.size_log2() < 2 {
                    h.min(octree.params().tile_size_mm() as u64 * min_permille)
                } else {
                    0
                };
                h.saturating_add(h / 5).saturating_add(refinement)
            } else {
                h
            };
            let f = cand_g.saturating_add(priority);
            scratch.open.push(Reverse(OpenEntry {
                f,
                h,
                canonical: octree.canonical_key(nb.id),
                state_idx,
            }));
        }

        if step_count >= budget {
            return FlightJobStatus::InProgress {
                expansions_done: *expansions,
            };
        }
    }

    FlightJobStatus::Failed(FlightQueryError::NoPath)
}

/// Reconstructs waypoints from the closed goal state, runs string pulling and optional
/// clearance-preserving corner smoothing, and computes final length and cost.
#[allow(clippy::too_many_arguments)]
fn finalize_path(
    octree: &FlightOctree,
    goal_idx: u32,
    start_mm: [i32; 3],
    goal_mm: [i32; 3],
    expansions: u32,
    snapped_start: bool,
    snapped_goal: bool,
    constraints: &FlightConstraints,
    scratch: &mut FlightScratch,
) -> FlightPath {
    scratch.raw_points.clear();
    let mut cur = goal_idx;
    let mut guard = 0usize;
    let max_chain = scratch.states.len().saturating_add(2);
    loop {
        let st = scratch.states[cur as usize];
        scratch.raw_points.push(st.point_mm);
        if st.parent == cur || guard >= max_chain {
            break;
        }
        let parent_st = scratch.states[st.parent as usize];
        if st.via_portal
            && let Some(portal_pt) = shared_portal_point(octree, parent_st.id, st.id, constraints)
        {
            scratch.raw_points.push(portal_pt);
        }
        cur = st.parent;
        guard += 1;
    }
    scratch.raw_points.reverse();
    if scratch.raw_points.first() != Some(&start_mm) {
        scratch.raw_points.insert(0, start_mm);
    }
    if scratch.raw_points.last() != Some(&goal_mm) {
        scratch.raw_points.push(goal_mm);
    }
    // Deduplicate adjacent identical points.
    scratch.raw_points.dedup();

    if constraints.smooth && scratch.raw_points.len() >= 3 {
        // 1. Cost-preserving 3D string pulling: collapse multi-leg sequences whenever a direct
        //    LOS segment exists and does not worsen node-size-weighted travel cost.
        scratch.pulled_points.clear();
        let n = scratch.raw_points.len();
        let mut i = 0usize;
        scratch.pulled_points.push(scratch.raw_points[0]);
        while i + 1 < n {
            // Precompute cumulative cost along raw chain from `i` forward.
            let mut best_j = i + 1;
            let mut chain_cost = trace_segment(
                octree,
                scratch.raw_points[i],
                scratch.raw_points[i + 1],
                constraints,
            )
            .map_or(u64::MAX, |t| t.weighted_cost);
            for j in (i + 2)..n {
                let leg = trace_segment(
                    octree,
                    scratch.raw_points[j - 1],
                    scratch.raw_points[j],
                    constraints,
                )
                .map_or(u64::MAX, |t| t.weighted_cost);
                chain_cost = chain_cost.saturating_add(leg);
                if let Some(direct) =
                    trace_segment(octree, scratch.raw_points[i], scratch.raw_points[j], constraints)
                    && direct.weighted_cost <= chain_cost
                {
                    best_j = j;
                }
            }
            scratch.pulled_points.push(scratch.raw_points[best_j]);
            i = best_j;
        }

        // 2. Clearance-preserving corner smoothing: pull sharp interior corners toward the
        //    midpoint of their neighbors only when both replacement segments pass exact 3D DDA
        //    and preserve cost.
        for _ in 0..constraints.smooth_iterations {
            if scratch.pulled_points.len() < 3 {
                break;
            }
            scratch.smooth_points.clear();
            scratch.smooth_points.push(scratch.pulled_points[0]);
            let m = scratch.pulled_points.len();
            for k in 1..(m - 1) {
                let prev = *scratch
                    .smooth_points
                    .last()
                    .unwrap_or(&scratch.pulled_points[k - 1]);
                let cur_pt = scratch.pulled_points[k];
                let next = scratch.pulled_points[k + 1];
                let cand = [
                    ((i64::from(prev[0]) + 2 * i64::from(cur_pt[0]) + i64::from(next[0])) / 4) as i32,
                    ((i64::from(prev[1]) + 2 * i64::from(cur_pt[1]) + i64::from(next[1])) / 4) as i32,
                    ((i64::from(prev[2]) + 2 * i64::from(cur_pt[2]) + i64::from(next[2])) / 4) as i32,
                ];
                let old_cost = trace_segment(octree, prev, cur_pt, constraints)
                    .and_then(|t1| {
                        trace_segment(octree, cur_pt, next, constraints)
                            .map(|t2| t1.weighted_cost.saturating_add(t2.weighted_cost))
                    })
                    .unwrap_or(u64::MAX);
                let new_cost = trace_segment(octree, prev, cand, constraints).and_then(|t1| {
                    trace_segment(octree, cand, next, constraints)
                        .map(|t2| t1.weighted_cost.saturating_add(t2.weighted_cost))
                });
                if let Some(nc) = new_cost
                    && nc <= old_cost
                {
                    scratch.smooth_points.push(cand);
                } else {
                    scratch.smooth_points.push(cur_pt);
                }
            }
            scratch.smooth_points.push(scratch.pulled_points[m - 1]);
            std::mem::swap(&mut scratch.pulled_points, &mut scratch.smooth_points);
        }
        std::mem::swap(&mut scratch.raw_points, &mut scratch.pulled_points);
    }

    // Compute exact final length and weighted cost from the verified waypoints.
    let mut length_mm = 0u64;
    let mut cost = 0u64;
    for pair in scratch.raw_points.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if let Some(tr) = trace_segment(octree, a, b, constraints) {
            length_mm = length_mm.saturating_add(tr.dist_mm);
            cost = cost.saturating_add(tr.weighted_cost);
        } else {
            let d = dist3_mm(a, b);
            length_mm = length_mm.saturating_add(d);
            cost = cost.saturating_add(d.saturating_mul(u64::from(constraints.cost.min_permille())));
        }
    }

    FlightPath {
        waypoints_mm: scratch.raw_points.clone(),
        cost,
        length_mm,
        expansions,
        snapped_start,
        snapped_goal,
    }
}

/// Representative world millimeter point inside `id`, clamped to the active altitude band so a
/// coarse node that touches an altitude boundary stays strictly inside `[min_alt, max_alt]`.
fn representative_point_mm(
    octree: &FlightOctree,
    id: FlightNodeId,
    constraints: &FlightConstraints,
) -> [i32; 3] {
    let mut pt = octree.node_center_mm(id).unwrap_or([0, 0, 0]);
    if let Some(lo) = constraints.min_altitude_mm
        && pt[1] < lo
    {
        pt[1] = lo;
    }
    if let Some(hi) = constraints.max_altitude_mm
        && pt[1] > hi
    {
        pt[1] = hi;
    }
    pt
}

/// Computes a point on the shared boundary face between two face-adjacent free nodes `a` and `b`,
/// nudged 1 mm inside the smaller node so both halves of `center(a) -> portal -> center(b)` stay
/// strictly inside `a ∪ b`.
fn shared_portal_point(
    octree: &FlightOctree,
    a: FlightNodeId,
    b: FlightNodeId,
    constraints: &FlightConstraints,
) -> Option<[i32; 3]> {
    let (alo, ahi) = octree.node_bounds_mm(a)?;
    let (blo, bhi) = octree.node_bounds_mm(b)?;
    let olo = [alo[0].max(blo[0]), alo[1].max(blo[1]), alo[2].max(blo[2])];
    let ohi = [ahi[0].min(bhi[0]), ahi[1].min(bhi[1]), ahi[2].min(bhi[2])];
    if olo[0] > ohi[0] || olo[1] > ohi[1] || olo[2] > ohi[2] {
        return None;
    }
    let mut pt = [
        clamp_mm((olo[0] + ohi[0]) / 2),
        clamp_mm((olo[1] + ohi[1]) / 2),
        clamp_mm((olo[2] + ohi[2]) / 2),
    ];
    // Push 1 mm inside the smaller node away from the shared face so world_to_voxel lands cleanly
    // inside the free volume rather than rounding onto an adjacent occupied face.
    let (slo, shi) = if a.size_log2() <= b.size_log2() {
        (alo, ahi)
    } else {
        (blo, bhi)
    };
    for axis in 0..3 {
        if olo[axis] == ohi[axis] {
            if olo[axis] == slo[axis] {
                pt[axis] = clamp_mm((olo[axis] + 1).min(shi[axis] - 1));
            } else if olo[axis] == shi[axis] {
                pt[axis] = clamp_mm((olo[axis] - 1).max(slo[axis] + 1));
            }
        }
    }
    if let Some(min_y) = constraints.min_altitude_mm
        && pt[1] < min_y
    {
        pt[1] = min_y;
    }
    if let Some(max_y) = constraints.max_altitude_mm
        && pt[1] > max_y
    {
        pt[1] = max_y;
    }
    let inflate = i64::from(octree.params().agent_radius_mm);
    if !constraints.point_allowed([i64::from(pt[0]), i64::from(pt[1]), i64::from(pt[2])], inflate) {
        return None;
    }
    Some(pt)
}

/// Snaps `point_mm` to the nearest free, constraint-valid voxel within `constraints.snap_radius_mm`.
/// Returns `(FlightNodeId, octree_node_idx, resolved_point_mm, was_snapped)`.
fn snap_endpoint(
    octree: &FlightOctree,
    point_mm: [i32; 3],
    constraints: &FlightConstraints,
) -> Option<(FlightNodeId, u32, [i32; 3], bool)> {
    let inflate = i64::from(octree.params().agent_radius_mm);
    let p64 = [
        i64::from(point_mm[0]),
        i64::from(point_mm[1]),
        i64::from(point_mm[2]),
    ];
    let v = octree.world_to_voxel(point_mm);

    if constraints.point_allowed(p64, inflate)
        && let Some((id, nidx)) = locate_valid_node_for_voxel(octree, v[0], v[1], v[2], constraints)
    {
        return Some((id, nidx, point_mm, false));
    }

    if constraints.snap_radius_mm <= 0 {
        return None;
    }

    let voxel_mm = i64::from(octree.params().voxel_size_mm);
    let max_rings = (constraints.snap_radius_mm as u64)
        .div_ceil(voxel_mm as u64)
        .min(64) as i32;
    let max_dist_sq = i128::from(constraints.snap_radius_mm) * i128::from(constraints.snap_radius_mm);

    struct SnapCandidate {
        dist_sq: i128,
        key: (i32, i32, i32),
        id: FlightNodeId,
        node_idx: u32,
        point_mm: [i32; 3],
    }

    let mut best: Option<SnapCandidate> = None;

    for ring in 0..=max_rings {
        // Early out once the minimum possible distance of the next Chebyshev shell exceeds best.
        if let Some(ref cand) = best {
            let min_shell_mm = i128::from((ring - 1).max(0)) * i128::from(voxel_mm);
            if min_shell_mm * min_shell_mm > cand.dist_sq {
                break;
            }
        }
        for dz in -ring..=ring {
            for dy in -ring..=ring {
                for dx in -ring..=ring {
                    if ring > 0 && dx.abs().max(dy.abs()).max(dz.abs()) != ring {
                        continue;
                    }
                    let gx = v[0] + dx;
                    let gy = v[1] + dy;
                    let gz = v[2] + dz;
                    if octree.is_voxel_occupied(gx, gy, gz) {
                        continue;
                    }
                    let origin = [gx, gy, gz].map(|axis| i64::from(axis) * voxel_mm);
                    let center = origin.map(|axis| axis + voxel_mm / 2);
                    // Prefer clearance at the center. At the edge of the snap sphere even the
                    // nearest valid voxel can have its center outside the allowed radius.
                    let center_sq = (0..3)
                        .map(|axis| i128::from(center[axis] - p64[axis]).pow(2))
                        .sum::<i128>();
                    let [cx, cy, cz] = if center_sq <= max_dist_sq
                        && constraints.point_allowed(center, inflate)
                    {
                        center
                    } else {
                        std::array::from_fn(|axis| p64[axis].clamp(origin[axis], origin[axis] + voxel_mm - 1))
                    };
                    if !constraints.point_allowed([cx, cy, cz], inflate) {
                        continue;
                    }
                    let ddx = i128::from(cx - p64[0]);
                    let ddy = i128::from(cy - p64[1]);
                    let ddz = i128::from(cz - p64[2]);
                    let d2 = ddx * ddx + ddy * ddy + ddz * ddz;
                    if d2 > max_dist_sq {
                        continue;
                    }
                    let key = (gx, gy, gz);
                    let better = match best {
                        None => true,
                        Some(ref cand) => d2 < cand.dist_sq || (d2 == cand.dist_sq && key < cand.key),
                    };
                    if better
                        && let Some((id, nidx)) = locate_valid_node_for_voxel(octree, gx, gy, gz, constraints)
                    {
                        best = Some(SnapCandidate {
                            dist_sq: d2,
                            key,
                            id,
                            node_idx: nidx,
                            point_mm: [clamp_mm(cx), clamp_mm(cy), clamp_mm(cz)],
                        });
                    }
                }
            }
        }
    }

    best.map(|cand| (cand.id, cand.node_idx, cand.point_mm, true))
}

/// Locates the largest valid (unblocked, un-split by constraints) [`FlightNodeId`] containing
/// global voxel `(gx, gy, gz)`. Returns `(FlightNodeId, octree_node_idx)` where `octree_node_idx`
/// is `u32::MAX` for a virtual sub-node split by dynamic constraints.
fn locate_valid_node_for_voxel(
    octree: &FlightOctree,
    gx: i32,
    gy: i32,
    gz: i32,
    constraints: &FlightConstraints,
) -> Option<(FlightNodeId, u32)> {
    let (coord, local) = octree.split_voxel(gx, gy, gz);
    let slot = octree.tile_slot(coord)?;
    let tile = octree.tile_by_slot(slot)?;
    let idx = tile.descend(local[0], local[1], local[2], 2);
    let node = &tile.nodes[idx as usize];
    let inflate = i64::from(octree.params().agent_radius_mm);
    let has_c = constraints.has_spatial_constraints();

    match node.kind {
        NodeKind::Occupied | NodeKind::Mixed => None,
        NodeKind::LeafMask => {
            let mask = tile.leaf_masks[node.payload as usize];
            let lx = (local[0] - node.voxel_min[0]) as u8;
            let ly = (local[1] - node.voxel_min[1]) as u8;
            let lz = (local[2] - node.voxel_min[2]) as u8;
            if ((mask >> leaf_bit(lx, ly, lz)) & 1) != 0 {
                return None;
            }
            let id = FlightNodeId::pack(slot, 0, local[0] as u8, local[1] as u8, local[2] as u8);
            if has_c {
                let c = octree.node_center_mm(id)?;
                if !constraints.point_allowed([i64::from(c[0]), i64::from(c[1]), i64::from(c[2])], inflate) {
                    return None;
                }
            }
            Some((id, idx))
        }
        NodeKind::Free => {
            let mut size_log2 = node.size_log2;
            let mut vx = node.voxel_min[0] as u8;
            let mut vy = node.voxel_min[1] as u8;
            let mut vz = node.voxel_min[2] as u8;
            let mut node_idx = idx;

            if !has_c {
                return Some((FlightNodeId::pack(slot, size_log2, vx, vy, vz), node_idx));
            }

            loop {
                let id = FlightNodeId::pack(slot, size_log2, vx, vy, vz);
                let (lo, hi) = octree.node_bounds_mm(id)?;
                if size_log2 == 0 {
                    let c = octree.node_center_mm(id)?;
                    return constraints
                        .point_allowed([i64::from(c[0]), i64::from(c[1]), i64::from(c[2])], inflate)
                        .then_some((id, node_idx));
                }
                match constraints.classify_box(lo, hi, inflate) {
                    BoxClass::Clear => return Some((id, node_idx)),
                    BoxClass::Blocked => return None,
                    BoxClass::Partial => {
                        size_log2 -= 1;
                        let half = 1u8 << size_log2;
                        if (local[0] as u8) >= vx + half {
                            vx += half;
                        }
                        if (local[1] as u8) >= vy + half {
                            vy += half;
                        }
                        if (local[2] as u8) >= vz + half {
                            vz += half;
                        }
                        node_idx = u32::MAX;
                    }
                }
            }
        }
    }
}

/// Emits all valid face-adjacent navigable neighbors of `id` into `out` in deterministic order.
fn collect_neighbors(
    octree: &FlightOctree,
    id: FlightNodeId,
    node_idx: u32,
    constraints: &FlightConstraints,
    scratch: &mut FlightScratch,
) {
    #[cfg(test)]
    {
        scratch.neighbor_scans += 1;
    }
    let out = &mut scratch.neighbors;
    let face_stack = &mut scratch.face_stack;
    let virt_stack = &mut scratch.virt_stack;
    out.clear();
    let slot = id.tile_slot();
    let Some(tile) = octree.tile_by_slot(slot) else {
        return;
    };
    let size_log2 = id.size_log2();
    let vx = id.vx();
    let vy = id.vy();
    let vz = id.vz();

    // Case 1: Virtual subdivided node (`node_idx == u32::MAX`): find neighbors across each of
    // the 6 faces by coordinate lookup.
    if node_idx == u32::MAX {
        let tv = i32::from(octree.params().tile_voxels);
        let size = 1i32 << size_log2;
        let gx0 = tile.coord.x * tv + i32::from(vx);
        let gy0 = tile.coord.y * tv + i32::from(vy);
        let gz0 = tile.coord.z * tv + i32::from(vz);
        for (dir, delta) in FACE_DELTAS.iter().enumerate() {
            let nx = if delta[0] < 0 {
                gx0 - 1
            } else if delta[0] > 0 {
                gx0 + size
            } else {
                gx0
            };
            let ny = if delta[1] < 0 {
                gy0 - 1
            } else if delta[1] > 0 {
                gy0 + size
            } else {
                gy0
            };
            let nz = if delta[2] < 0 {
                gz0 - 1
            } else if delta[2] > 0 {
                gz0 + size
            } else {
                gz0
            };
            emit_neighbor_at_voxel(
                octree,
                id,
                nx,
                ny,
                nz,
                size_log2,
                opposite_face(dir),
                constraints,
                out,
                face_stack,
                virt_stack,
            );
        }
        return;
    }

    let node = &tile.nodes[node_idx as usize];

    // Case 2: Fine voxel (`size_log2 == 0`) inside a 4×4×4 `LeafMask` brick.
    if size_log2 == 0 && node.kind == NodeKind::LeafMask {
        let mask = tile.leaf_masks[node.payload as usize];
        let bx = node.voxel_min[0] as u8;
        let by = node.voxel_min[1] as u8;
        let bz = node.voxel_min[2] as u8;
        let lx = vx - bx;
        let ly = vy - by;
        let lz = vz - bz;
        let tv = i32::from(octree.params().tile_voxels);

        for (dir, delta) in FACE_DELTAS.iter().enumerate() {
            let nlx = i32::from(lx) + delta[0];
            let nly = i32::from(ly) + delta[1];
            let nlz = i32::from(lz) + delta[2];
            if (0..4).contains(&nlx) && (0..4).contains(&nly) && (0..4).contains(&nlz) {
                let bit = leaf_bit(nlx as u8, nly as u8, nlz as u8);
                if ((mask >> bit) & 1) == 0 {
                    let nid = FlightNodeId::pack(slot, 0, bx + nlx as u8, by + nly as u8, bz + nlz as u8);
                    if fine_voxel_allowed(octree, nid, constraints) {
                        out.push(NeighborEntry { id: nid, node_idx });
                    }
                }
            } else {
                let link = node.neighbors[dir];
                if !link.is_some() {
                    continue;
                }
                let Some(ntile) = octree.tile_by_slot(link.tile) else {
                    continue;
                };
                let nnode = &ntile.nodes[link.node as usize];
                match nnode.kind {
                    NodeKind::Occupied => {}
                    NodeKind::Free => {
                        let gx = tile.coord.x * tv + i32::from(vx) + delta[0];
                        let gy = tile.coord.y * tv + i32::from(vy) + delta[1];
                        let gz = tile.coord.z * tv + i32::from(vz) + delta[2];
                        let (_, nlocal) = octree.split_voxel(gx, gy, gz);
                        emit_free_octree_node(
                            octree,
                            id,
                            link.tile,
                            link.node,
                            [nlocal[0] as u8, nlocal[1] as u8, nlocal[2] as u8],
                            0,
                            opposite_face(dir),
                            constraints,
                            out,
                            virt_stack,
                        );
                    }
                    NodeKind::LeafMask => {
                        // Aligned fine voxel across the shared 4×4 face of the adjacent brick.
                        let gx = tile.coord.x * tv + i32::from(vx) + delta[0];
                        let gy = tile.coord.y * tv + i32::from(vy) + delta[1];
                        let gz = tile.coord.z * tv + i32::from(vz) + delta[2];
                        let (_, nlocal) = octree.split_voxel(gx, gy, gz);
                        let flx = (nlocal[0] - nnode.voxel_min[0]) as u8;
                        let fly = (nlocal[1] - nnode.voxel_min[1]) as u8;
                        let flz = (nlocal[2] - nnode.voxel_min[2]) as u8;
                        let nmask = ntile.leaf_masks[nnode.payload as usize];
                        if ((nmask >> leaf_bit(flx, fly, flz)) & 1) == 0 {
                            let nid = FlightNodeId::pack(
                                link.tile,
                                0,
                                nlocal[0] as u8,
                                nlocal[1] as u8,
                                nlocal[2] as u8,
                            );
                            if fine_voxel_allowed(octree, nid, constraints) {
                                out.push(NeighborEntry {
                                    id: nid,
                                    node_idx: link.node,
                                });
                            }
                        }
                    }
                    NodeKind::Mixed => {
                        // A LeafMask is at size_log2 == 2 (finest octree level), so its neighbor
                        // link never targets a Mixed node, but handle gracefully anyway.
                        let gx = tile.coord.x * tv + i32::from(vx) + delta[0];
                        let gy = tile.coord.y * tv + i32::from(vy) + delta[1];
                        let gz = tile.coord.z * tv + i32::from(vz) + delta[2];
                        if let Some((nid, nidx)) =
                            locate_valid_node_for_voxel(octree, gx, gy, gz, constraints)
                        {
                            out.push(NeighborEntry {
                                id: nid,
                                node_idx: nidx,
                            });
                        }
                    }
                }
            }
        }
        return;
    }

    // Case 3: Whole `Free` octree node (`size_log2 >= 2`).
    let tv = i32::from(octree.params().tile_voxels);
    let size = 1i32 << size_log2;
    let gx0 = tile.coord.x * tv + i32::from(vx);
    let gy0 = tile.coord.y * tv + i32::from(vy);
    let gz0 = tile.coord.z * tv + i32::from(vz);
    for (dir, delta) in FACE_DELTAS.iter().enumerate() {
        let link = node.neighbors[dir];
        if !link.is_some() {
            continue;
        }
        let nx = if delta[0] < 0 {
            gx0 - 1
        } else if delta[0] > 0 {
            gx0 + size
        } else {
            gx0
        };
        let ny = if delta[1] < 0 {
            gy0 - 1
        } else if delta[1] > 0 {
            gy0 + size
        } else {
            gy0
        };
        let nz = if delta[2] < 0 {
            gz0 - 1
        } else if delta[2] > 0 {
            gz0 + size
        } else {
            gz0
        };
        let (_, nlocal) = octree.split_voxel(nx, ny, nz);
        emit_face_link(
            octree,
            id,
            link,
            [nlocal[0] as u8, nlocal[1] as u8, nlocal[2] as u8],
            size_log2,
            opposite_face(dir),
            constraints,
            out,
            face_stack,
            virt_stack,
        );
    }
}

/// Checks whether a single fine voxel satisfies active altitude/no-fly constraints.
#[inline]
fn fine_voxel_allowed(octree: &FlightOctree, id: FlightNodeId, constraints: &FlightConstraints) -> bool {
    if !constraints.has_spatial_constraints() {
        return true;
    }
    let Some(c) = octree.node_center_mm(id) else {
        return false;
    };
    constraints.point_allowed(
        [i64::from(c[0]), i64::from(c[1]), i64::from(c[2])],
        i64::from(octree.params().agent_radius_mm),
    )
}

/// Looks up the node at global voxel `(nx, ny, nz)` (at most `caller_size_log2` large if Mixed)
/// and emits all touching neighbors on `touch_face`.
#[allow(clippy::too_many_arguments)]
fn emit_neighbor_at_voxel(
    octree: &FlightOctree,
    caller_id: FlightNodeId,
    nx: i32,
    ny: i32,
    nz: i32,
    caller_size_log2: u8,
    touch_face: usize,
    constraints: &FlightConstraints,
    out: &mut Vec<NeighborEntry>,
    face_stack: &mut Vec<(u32, u32)>,
    virt_stack: &mut Vec<(u32, u8, u8, u8, u8)>,
) {
    let (coord, local) = octree.split_voxel(nx, ny, nz);
    let Some(slot) = octree.tile_slot(coord) else {
        return;
    };
    let Some(tile) = octree.tile_by_slot(slot) else {
        return;
    };
    let stop = caller_size_log2.max(2);
    let nidx = tile.descend(local[0], local[1], local[2], stop);
    let nnode = &tile.nodes[nidx as usize];
    if caller_size_log2 == 0 && nnode.kind == NodeKind::LeafMask {
        let flx = (local[0] - nnode.voxel_min[0]) as u8;
        let fly = (local[1] - nnode.voxel_min[1]) as u8;
        let flz = (local[2] - nnode.voxel_min[2]) as u8;
        let mask = tile.leaf_masks[nnode.payload as usize];
        if ((mask >> leaf_bit(flx, fly, flz)) & 1) == 0 {
            let nid = FlightNodeId::pack(slot, 0, local[0] as u8, local[1] as u8, local[2] as u8);
            if fine_voxel_allowed(octree, nid, constraints) {
                out.push(NeighborEntry {
                    id: nid,
                    node_idx: nidx,
                });
            }
        }
        return;
    }
    if caller_size_log2 == 1 && nnode.kind == NodeKind::LeafMask {
        // Virtual 2×2×2 node touching a 4×4×4 leaf brick: emit only the 2×2 fine voxels touching.
        let mask = tile.leaf_masks[nnode.payload as usize];
        let bx = nnode.voxel_min[0] as u8;
        let by = nnode.voxel_min[1] as u8;
        let bz = nnode.voxel_min[2] as u8;
        let base_lx = (local[0] - nnode.voxel_min[0]) as u8;
        let base_ly = (local[1] - nnode.voxel_min[1]) as u8;
        let base_lz = (local[2] - nnode.voxel_min[2]) as u8;
        let rx = if touch_face < 2 {
            base_lx..=base_lx
        } else {
            (base_lx & !1)..=((base_lx & !1) + 1)
        };
        let ry = if (2..4).contains(&touch_face) {
            base_ly..=base_ly
        } else {
            (base_ly & !1)..=((base_ly & !1) + 1)
        };
        let rz = if touch_face >= 4 {
            base_lz..=base_lz
        } else {
            (base_lz & !1)..=((base_lz & !1) + 1)
        };
        for z in rz {
            for y in ry.clone() {
                for x in rx.clone() {
                    if ((mask >> leaf_bit(x, y, z)) & 1) == 0 {
                        let nid = FlightNodeId::pack(slot, 0, bx + x, by + y, bz + z);
                        if fine_voxel_allowed(octree, nid, constraints) {
                            out.push(NeighborEntry {
                                id: nid,
                                node_idx: nidx,
                            });
                        }
                    }
                }
            }
        }
        return;
    }
    emit_face_link(
        octree,
        caller_id,
        NodeLink {
            tile: slot,
            node: nidx,
        },
        [local[0] as u8, local[1] as u8, local[2] as u8],
        caller_size_log2,
        touch_face,
        constraints,
        out,
        face_stack,
        virt_stack,
    );
}

/// Emits all free neighbors reachable across `link` on `touch_face` (`0..6`: the face of the
/// target node touching the caller).
#[allow(clippy::too_many_arguments)]
fn emit_face_link(
    octree: &FlightOctree,
    caller_id: FlightNodeId,
    link: NodeLink,
    entry_local: [u8; 3],
    caller_size_log2: u8,
    touch_face: usize,
    constraints: &FlightConstraints,
    out: &mut Vec<NeighborEntry>,
    face_stack: &mut Vec<(u32, u32)>,
    virt_stack: &mut Vec<(u32, u8, u8, u8, u8)>,
) {
    face_stack.clear();
    face_stack.push((link.tile, link.node));
    let face_octs = face_octants(touch_face);

    while let Some((tslot, nidx)) = face_stack.pop() {
        let Some(tile) = octree.tile_by_slot(tslot) else {
            continue;
        };
        let node = &tile.nodes[nidx as usize];
        match node.kind {
            NodeKind::Occupied => {}
            NodeKind::Free => {
                emit_free_octree_node(
                    octree,
                    caller_id,
                    tslot,
                    nidx,
                    entry_local,
                    caller_size_log2,
                    touch_face,
                    constraints,
                    out,
                    virt_stack,
                );
            }
            NodeKind::Mixed => {
                // Push in reverse so pop visits the 4 touching octants in fixed ascending order.
                for &oct in face_octs.iter().rev() {
                    face_stack.push((tslot, node.payload + u32::from(oct)));
                }
            }
            NodeKind::LeafMask => {
                let mask = tile.leaf_masks[node.payload as usize];
                let bx = node.voxel_min[0] as u8;
                let by = node.voxel_min[1] as u8;
                let bz = node.voxel_min[2] as u8;
                // Emit free fine voxels on the 4×4 face of this brick touching the caller.
                let (rx, ry, rz) = match touch_face {
                    0 => (0..=0, 0..=3, 0..=3),
                    1 => (3..=3, 0..=3, 0..=3),
                    2 => (0..=3, 0..=0, 0..=3),
                    3 => (0..=3, 3..=3, 0..=3),
                    4 => (0..=3, 0..=3, 0..=0),
                    _ => (0..=3, 0..=3, 3..=3),
                };
                for lz in rz {
                    for ly in ry.clone() {
                        for lx in rx.clone() {
                            if ((mask >> leaf_bit(lx, ly, lz)) & 1) == 0 {
                                let nid = FlightNodeId::pack(tslot, 0, bx + lx, by + ly, bz + lz);
                                if fine_voxel_allowed(octree, nid, constraints) {
                                    out.push(NeighborEntry {
                                        id: nid,
                                        node_idx: nidx,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Whether two axis-aligned millimeter boxes `[alo, ahi]` and `[blo, bhi]` overlap in interior
/// volume (strictly positive overlap on all 3 axes).
#[inline]
fn boxes_overlap_interior(alo: [i64; 3], ahi: [i64; 3], blo: [i64; 3], bhi: [i64; 3]) -> bool {
    alo[0] < bhi[0]
        && ahi[0] > blo[0]
        && alo[1] < bhi[1]
        && ahi[1] > blo[1]
        && alo[2] < bhi[2]
        && ahi[2] > blo[2]
}

/// Emits a `Free` octree node directly when clear of dynamic constraints, or descends toward
/// `entry_local` and subdivides `touch_face` down to clear sub-volumes when straddling an
/// altitude or no-fly boundary.
#[allow(clippy::too_many_arguments)]
fn emit_free_octree_node(
    octree: &FlightOctree,
    caller_id: FlightNodeId,
    tslot: u32,
    nidx: u32,
    entry_local: [u8; 3],
    caller_size_log2: u8,
    touch_face: usize,
    constraints: &FlightConstraints,
    out: &mut Vec<NeighborEntry>,
    virt_stack: &mut Vec<(u32, u8, u8, u8, u8)>,
) {
    let Some(tile) = octree.tile_by_slot(tslot) else {
        return;
    };
    let node = &tile.nodes[nidx as usize];
    let id = FlightNodeId::pack(
        tslot,
        node.size_log2,
        node.voxel_min[0] as u8,
        node.voxel_min[1] as u8,
        node.voxel_min[2] as u8,
    );
    if !constraints.has_spatial_constraints() {
        out.push(NeighborEntry { id, node_idx: nidx });
        return;
    }
    let inflate = i64::from(octree.params().agent_radius_mm);
    let Some((lo, hi)) = octree.node_bounds_mm(id) else {
        return;
    };
    let Some((caller_lo, caller_hi)) = octree.node_bounds_mm(caller_id) else {
        return;
    };
    match constraints.classify_box(lo, hi, inflate) {
        BoxClass::Clear => {
            if !boxes_overlap_interior(lo, hi, caller_lo, caller_hi) {
                out.push(NeighborEntry { id, node_idx: nidx });
            }
        }
        BoxClass::Blocked => {}
        BoxClass::Partial => {
            // Descend toward `entry_local` until we reach a Clear disjoint octant or reach
            // `caller_size_log2` aligned across the shared face from the caller.
            let mut cur_sl2 = node.size_log2;
            let mut vx = node.voxel_min[0] as u8;
            let mut vy = node.voxel_min[1] as u8;
            let mut vz = node.voxel_min[2] as u8;
            let n_span = 1u8 << cur_sl2;
            let clamped = [
                entry_local[0].clamp(vx, vx.saturating_add(n_span - 1)),
                entry_local[1].clamp(vy, vy.saturating_add(n_span - 1)),
                entry_local[2].clamp(vz, vz.saturating_add(n_span - 1)),
            ];

            while cur_sl2 > caller_size_log2 {
                cur_sl2 -= 1;
                let half = 1u8 << cur_sl2;
                if clamped[0] >= vx + half {
                    vx += half;
                }
                if clamped[1] >= vy + half {
                    vy += half;
                }
                if clamped[2] >= vz + half {
                    vz += half;
                }
                let cid = FlightNodeId::pack(tslot, cur_sl2, vx, vy, vz);
                let Some((clo, chi)) = octree.node_bounds_mm(cid) else {
                    return;
                };
                if cur_sl2 == 0 {
                    if fine_voxel_allowed(octree, cid, constraints)
                        && !boxes_overlap_interior(clo, chi, caller_lo, caller_hi)
                    {
                        out.push(NeighborEntry {
                            id: cid,
                            node_idx: u32::MAX,
                        });
                    }
                    return;
                }
                match constraints.classify_box(clo, chi, inflate) {
                    BoxClass::Blocked => return,
                    BoxClass::Clear => {
                        if !boxes_overlap_interior(clo, chi, caller_lo, caller_hi) {
                            out.push(NeighborEntry {
                                id: cid,
                                node_idx: u32::MAX,
                            });
                            return;
                        }
                    }
                    BoxClass::Partial => {}
                }
            }

            // Now `cur_sl2 <= caller_size_log2` and this octant sits directly across `touch_face`.
            let aligned_id = FlightNodeId::pack(tslot, cur_sl2, vx, vy, vz);
            let Some((alo, ahi)) = octree.node_bounds_mm(aligned_id) else {
                return;
            };
            if cur_sl2 == 0 {
                if fine_voxel_allowed(octree, aligned_id, constraints)
                    && !boxes_overlap_interior(alo, ahi, caller_lo, caller_hi)
                {
                    out.push(NeighborEntry {
                        id: aligned_id,
                        node_idx: u32::MAX,
                    });
                }
                return;
            }
            match constraints.classify_box(alo, ahi, inflate) {
                BoxClass::Blocked => return,
                BoxClass::Clear => {
                    if !boxes_overlap_interior(alo, ahi, caller_lo, caller_hi) {
                        out.push(NeighborEntry {
                            id: aligned_id,
                            node_idx: u32::MAX,
                        });
                    }
                    return;
                }
                BoxClass::Partial => {}
            }

            virt_stack.clear();
            virt_stack.push((tslot, cur_sl2, vx, vy, vz));
            let face_octs = face_octants(touch_face);
            while let Some((s, sl2, x, y, z)) = virt_stack.pop() {
                if sl2 == 0 {
                    let vid = FlightNodeId::pack(s, 0, x, y, z);
                    if fine_voxel_allowed(octree, vid, constraints) {
                        out.push(NeighborEntry {
                            id: vid,
                            node_idx: u32::MAX,
                        });
                    }
                    continue;
                }
                let child_sl2 = sl2 - 1;
                let half = 1u8 << child_sl2;
                for &oct in face_octs.iter().rev() {
                    let cx = x + (oct & 1) * half;
                    let cy = y + ((oct >> 1) & 1) * half;
                    let cz = z + ((oct >> 2) & 1) * half;
                    let cid = FlightNodeId::pack(s, child_sl2, cx, cy, cz);
                    let Some((clo, chi)) = octree.node_bounds_mm(cid) else {
                        continue;
                    };
                    if child_sl2 == 0 {
                        if fine_voxel_allowed(octree, cid, constraints) {
                            out.push(NeighborEntry {
                                id: cid,
                                node_idx: u32::MAX,
                            });
                        }
                    } else {
                        match constraints.classify_box(clo, chi, inflate) {
                            BoxClass::Clear => out.push(NeighborEntry {
                                id: cid,
                                node_idx: u32::MAX,
                            }),
                            BoxClass::Blocked => {}
                            BoxClass::Partial => {
                                virt_stack.push((s, child_sl2, cx, cy, cz));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The 4 child octant indices `(ox | (oy << 1) | (oz << 2))` lying on `face` (`0..6`).
#[inline]
const fn face_octants(face: usize) -> [u8; 4] {
    match face {
        0 => [0, 2, 4, 6], // -X (ox = 0)
        1 => [1, 3, 5, 7], // +X (ox = 1)
        2 => [0, 1, 4, 5], // -Y (oy = 0)
        3 => [2, 3, 6, 7], // +Y (oy = 1)
        4 => [0, 1, 2, 3], // -Z (oz = 0)
        _ => [4, 5, 6, 7], // +Z (oz = 1)
    }
}

// The nonnegative weights sum to at most u32::MAX. Their weighted sum of signed
// i32 endpoints fits i64 even across the origin. A single floor division by
// (denom * voxel_mm) preserves the two floors for millimeters and voxel index.
#[inline]
fn ray_voxel(start: i64, end: i64, n: i64, denom: i64, voxel_mm: i64) -> i32 {
    let position = start * (denom - n) + end * n;
    position.div_euclid(denom * voxel_mm) as i32
}

#[test]
fn ray_voxel_matches_rational_floors_across_the_signed_world() {
    for start in [i32::MIN, -1001, -1, 0, 999, i32::MAX] {
        for end in [i32::MAX, 1001, 0, -1000, i32::MIN] {
            let a = i128::from(start);
            let b = i128::from(end);
            let distance = (3 * (b - a).pow(2)) as u128;
            assert_eq!(dist3_mm([start; 3], [end; 3]), distance.isqrt() as u64);
            for denom in [1, 3, 1000, i64::from(u32::MAX)] {
                for n in [0, 1, denom / 2, denom - 1, denom] {
                    let mm = a + ((b - a) * i128::from(n)).div_euclid(i128::from(denom));
                    for size in [100, 999, 1000, 10000] {
                        let voxel = ray_voxel(i64::from(start), i64::from(end), n, denom, size);
                        assert_eq!(i128::from(voxel), mm.div_euclid(i128::from(size)));
                    }
                }
            }
        }
    }
}

/// Exact integer-rational hierarchical supercover 3D DDA line-of-sight & weighted cost trace
/// from `a_mm` to `b_mm`.
///
/// Jumps coarse `Free` octree nodes in one step while stepping fine voxels inside `LeafMask`
/// bricks and checking all tied corner-adjacent voxels so diagonals never graze occupied voxels.
fn trace_segment(
    octree: &FlightOctree,
    a_mm: [i32; 3],
    b_mm: [i32; 3],
    constraints: &FlightConstraints,
) -> Option<SegmentTrace> {
    let a = [i64::from(a_mm[0]), i64::from(a_mm[1]), i64::from(a_mm[2])];
    let b = [i64::from(b_mm[0]), i64::from(b_mm[1]), i64::from(b_mm[2])];
    let inflate = i64::from(octree.params().agent_radius_mm);

    if constraints.has_spatial_constraints() && !constraints.segment_allowed(a, b, inflate) {
        return None;
    }

    let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
    let ad = [d[0].abs(), d[1].abs(), d[2].abs()];
    let step = [d[0].signum() as i32, d[1].signum() as i32, d[2].signum() as i32];
    let dist = dist3_mm(a_mm, b_mm);

    let voxel_mm = i64::from(octree.params().voxel_size_mm);
    let tv = i32::from(octree.params().tile_voxels);
    let mut cur = octree.world_to_voxel(a_mm);
    let end = octree.world_to_voxel(b_mm);

    if cur == end {
        let id = octree.locate_free_node(cur[0], cur[1], cur[2])?;
        let p = u64::from(constraints.cost.permille_for(id.size_log2()));
        return Some(SegmentTrace {
            dist_mm: dist,
            weighted_cost: dist.saturating_mul(p),
        });
    }

    let max_steps = (end[0] - cur[0]).abs() + (end[1] - cur[1]).abs() + (end[2] - cur[2]).abs() + 16;

    let mut t_prev_fp: u64 = 0;
    let mut weighted_fp_acc: u128 = 0;
    let mut cached_tile: Option<&super::FlightTile> = None;

    for _ in 0..max_steps {
        let (coord, local) = octree.split_voxel(cur[0], cur[1], cur[2]);
        let tile = match cached_tile {
            Some(tile) if tile.coord == coord => tile,
            _ => {
                let tile = octree.tile(coord)?;
                cached_tile = Some(tile);
                tile
            }
        };
        let nidx = tile.descend(local[0], local[1], local[2], 2);
        let node = &tile.nodes[nidx as usize];

        let (box_v_min, box_v_max, size_log2) = match node.kind {
            NodeKind::Occupied | NodeKind::Mixed => return None,
            NodeKind::LeafMask => {
                let mask = tile.leaf_masks[node.payload as usize];
                let lx = (local[0] - node.voxel_min[0]) as u8;
                let ly = (local[1] - node.voxel_min[1]) as u8;
                let lz = (local[2] - node.voxel_min[2]) as u8;
                if ((mask >> leaf_bit(lx, ly, lz)) & 1) != 0 {
                    return None;
                }
                (cur, [cur[0] + 1, cur[1] + 1, cur[2] + 1], 0u8)
            }
            NodeKind::Free => {
                let s = 1i32 << node.size_log2;
                let gx = tile.coord.x * tv + i32::from(node.voxel_min[0]);
                let gy = tile.coord.y * tv + i32::from(node.voxel_min[1]);
                let gz = tile.coord.z * tv + i32::from(node.voxel_min[2]);
                ([gx, gy, gz], [gx + s, gy + s, gz + s], node.size_log2)
            }
        };

        let permille = u64::from(constraints.cost.permille_for(size_log2));

        // Reached the node containing the endpoint: finish cleanly.
        if end[0] >= box_v_min[0]
            && end[0] < box_v_max[0]
            && end[1] >= box_v_min[1]
            && end[1] < box_v_max[1]
            && end[2] >= box_v_min[2]
            && end[2] < box_v_max[2]
        {
            let rem = TRACE_FP_ONE.saturating_sub(t_prev_fp);
            weighted_fp_acc += u128::from(rem) * u128::from(permille);
            let avg_permille = (weighted_fp_acc + u128::from(TRACE_FP_ONE / 2)) / u128::from(TRACE_FP_ONE);
            let weighted_cost = ((u128::from(dist) * avg_permille) as u64)
                .max(dist.saturating_mul(u64::from(constraints.cost.min_permille())));
            return Some(SegmentTrace {
                dist_mm: dist,
                weighted_cost,
            });
        }

        // Compute exact rational exit time `t_k = num_k / ad_k` for each active axis.
        let mut exit_num = [0i128; 3];
        let mut active = [false; 3];
        for axis in 0..3 {
            if step[axis] == 0 {
                continue;
            }
            let exit_v = if step[axis] > 0 {
                box_v_max[axis]
            } else {
                box_v_min[axis]
            };
            let plane_mm = i64::from(exit_v) * voxel_mm;
            let raw = (plane_mm - a[axis]) * i64::from(step[axis]);
            exit_num[axis] = i128::from(raw.max(0));
            active[axis] = true;
        }

        // Find minimum rational `exit_num[k] / ad[k]` across active axes.
        let mut best_axis = usize::MAX;
        for axis in 0..3 {
            if !active[axis] {
                continue;
            }
            if best_axis == usize::MAX {
                best_axis = axis;
            } else {
                let lhs = exit_num[axis] * i128::from(ad[best_axis]);
                let rhs = exit_num[best_axis] * i128::from(ad[axis]);
                if lhs < rhs {
                    best_axis = axis;
                }
            }
        }
        if best_axis == usize::MAX {
            return None;
        }

        // Identify all axes tied at the exact same minimum rational exit time.
        let best_n = exit_num[best_axis];
        let best_d = i128::from(ad[best_axis]);
        if best_n > best_d {
            return None;
        }

        // 0 <= n <= d <= u32::MAX, since d is an endpoint difference.
        let n = best_n as i64;
        let denom = best_d as i64;
        let t_exit_fp = (n as u64 * TRACE_FP_ONE) / denom as u64;
        let delta_fp = t_exit_fp.saturating_sub(t_prev_fp);
        weighted_fp_acc += u128::from(delta_fp) * u128::from(permille);
        t_prev_fp = t_exit_fp;

        let mut tied = [false; 3];
        let mut tied_count = 0usize;
        for axis in 0..3 {
            // At t = 1 only a positive crossing enters a new half-open voxel. Visit that
            // voxel (zero remaining cost) and all side voxels of an edge or corner crossing.
            if active[axis]
                && (best_n < best_d || step[axis] > 0)
                && exit_num[axis] * best_d == best_n * i128::from(ad[axis])
            {
                tied[axis] = true;
                tied_count += 1;
            }
        }

        // Compute entry voxel on the exit face.
        let mut next = [0i32; 3];
        for axis in 0..3 {
            if tied[axis] {
                next[axis] = if step[axis] > 0 {
                    box_v_max[axis]
                } else {
                    box_v_min[axis] - 1
                };
            } else {
                let vox = ray_voxel(a[axis], b[axis], n, denom, voxel_mm);
                next[axis] = vox.clamp(box_v_min[axis], box_v_max[axis] - 1);
            }
        }

        // Supercover tie check: when the ray passes cleanly through a voxel edge or corner
        // (`tied_count >= 2`), require every adjacent side voxel on that edge/corner to be free
        // so the path never clips an occupied voxel corner.
        if tied_count >= 2 {
            // Base voxel just inside the leaving corner of this box.
            let mut inside = next;
            for axis in 0..3 {
                if tied[axis] {
                    inside[axis] = if step[axis] > 0 {
                        box_v_max[axis] - 1
                    } else {
                        box_v_min[axis]
                    };
                }
            }
            for mask_bits in 1u8..7u8 {
                let mut valid_subset = true;
                let mut probe = inside;
                let mut bits_used = 0usize;
                for axis in 0..3 {
                    if ((mask_bits >> axis) & 1) != 0 {
                        if !tied[axis] {
                            valid_subset = false;
                            break;
                        }
                        probe[axis] = next[axis];
                        bits_used += 1;
                    }
                }
                if valid_subset
                    && bits_used > 0
                    && bits_used < tied_count
                    && octree.is_voxel_occupied(probe[0], probe[1], probe[2])
                {
                    return None;
                }
            }
        }

        cur = next;
    }

    None
}
