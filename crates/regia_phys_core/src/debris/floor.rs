// SPDX-License-Identifier: MPL-2.0
//! Shared support and rest queries for all debris evaluators.
use super::error::DebrisError;
use crate::geom::height::{self, HeightGrid};
use crate::linalg::{Aabb, Vec3};

/// Floor surface sample returned by [`DebrisFloor::floor_at`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisFloorSample {
    /// World-space floor elevation (`y`), meters.
    pub height: f32,
    /// Unit outward surface normal at the sample point.
    pub normal: Vec3,
}

/// Shared support, recovery, sweep, and rest query contract for debris tiers.
///
/// Implementations inspect `pos` (using `pos.x` and `pos.z`, and `pos.y` for multi-level geometry)
/// and return the supporting floor's height and outward normal, or `None` over a hole or outside
/// the surface.
///
/// Callbacks must return finite heights and unit upward normals using deterministic arithmetic.
pub trait DebrisFloor {
    /// Returns the floor supporting `pos`, or `None` when there is no floor below.
    fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample>;

    /// Support used only to recover a below-floor start. Layered providers may use an explicit
    /// search-above band; absent support does not imply that a nearby higher deck should be chosen.
    fn recovery_floor(&self, pos: Vec3) -> Option<DebrisFloorSample> {
        self.floor_at(pos)
    }

    /// Earliest incoming hit of the complete segment, including interior cells and triangles.
    /// Tangential and outgoing contacts return no hit. The budget bounds visited primitives;
    /// an exhausted or unavailable query returns an error, never a false clear segment.
    fn sweep(&self, _from: Vec3, _to: Vec3, _budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
        Err(DebrisError::UnsupportedSweep)
    }

    /// Supporting height for a body with this half-height; adapters may enforce headroom.
    fn rest_floor(&self, x: f32, z: f32, y_ref: f32, _hull_half_height: f32) -> Option<f32> {
        self.floor_at(Vec3::new(x, y_ref, z)).map(|sample| sample.height)
    }
}

impl<F> DebrisFloor for F
where
    F: Fn(Vec3) -> Option<(f32, Vec3)> + ?Sized,
{
    #[inline]
    fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample> {
        self(pos).map(|(height, normal)| DebrisFloorSample { height, normal })
    }
}

impl DebrisFloor for HeightGrid {
    fn sweep(&self, from: Vec3, to: Vec3, budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
        if !matches!(self.interp(), height::HeightInterp::TwoTriangle { .. }) || !self.patches().is_empty() {
            return Err(DebrisError::UnsupportedSweep);
        }
        // The triangle source covers the finite lattice, not extrapolated clamp/wrap surfaces.
        let f = self.frame();
        let max_x = f.origin[0] + (self.cols() - 1) as f32 * f.spacing;
        let max_z = f.origin[1] + (self.rows() - 1) as f32 * f.spacing;
        if matches!(
            self.edge_rule(),
            height::EdgeRule::Wrap | height::EdgeRule::Extrapolate | height::EdgeRule::Custom(_)
        ) || self.cell_rule() != height::CellRule::Floor
            || (matches!(self.edge_rule(), height::EdgeRule::Clamp)
                && [from, to]
                    .iter()
                    .any(|p| p.x < f.origin[0] || p.x > max_x || p.z < f.origin[1] || p.z > max_z))
        {
            return Err(DebrisError::UnsupportedSweep);
        }
        triangle_sweep(self, from, to, budget)
    }

    #[inline]
    fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample> {
        let h = self.sample_checked(pos.x, pos.z)?;
        let grad = self.base_gradient(pos.x, pos.z);
        let n = height::normal(grad);
        Some(DebrisFloorSample {
            height: h,
            normal: Vec3::new(n[0], n[1], n[2]),
        })
    }
}

/// An infinite horizontal plane floor at a constant elevation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlatFloor {
    /// Plane elevation (`y`), meters.
    pub height: f32,
    /// Outward surface normal (default `+Y`). Sweeps require `+Y`; other normals are
    /// available only to historical endpoint callbacks. Use [`PlaneFloor`] for a slope.
    pub normal: Vec3,
}

impl FlatFloor {
    /// Horizontal floor at elevation `height` with `+Y` normal.
    #[must_use]
    pub const fn at(height: f32) -> Self {
        Self {
            height,
            normal: Vec3::Y,
        }
    }
}

impl Default for FlatFloor {
    fn default() -> Self {
        Self::at(0.0)
    }
}

impl DebrisFloor for FlatFloor {
    fn sweep(&self, from: Vec3, to: Vec3, _budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
        if self.normal != Vec3::Y {
            return Err(DebrisError::InvalidInput);
        }
        plane_hit(from, to, Vec3::new(0.0, self.height, 0.0), self.normal)
    }

    #[inline]
    fn floor_at(&self, _pos: Vec3) -> Option<DebrisFloorSample> {
        Some(DebrisFloorSample {
            height: self.height,
            normal: self.normal,
        })
    }
}

/// Adapter wrapping a height-only `(x, z) -> Option<f32>` function as a [`DebrisFloor`] with a `+Y`
/// outward normal.
#[derive(Clone, Copy, Debug)]
pub struct HeightFnFloor<F>(pub F);

impl<F> DebrisFloor for HeightFnFloor<F>
where
    F: Fn(f32, f32) -> Option<f32>,
{
    #[inline]
    fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample> {
        (self.0)(pos.x, pos.z).map(|height| DebrisFloorSample {
            height,
            normal: Vec3::Y,
        })
    }
}

/// Height-only adapter for existing terrain consumers; swept queries require an explicit backend.
pub struct TerrainFloor<'a, T: crate::geom::TerrainHeight + ?Sized>(pub &'a T);

impl<T: crate::geom::TerrainHeight + ?Sized> DebrisFloor for TerrainFloor<'_, T> {
    fn floor_at(&self, pos: Vec3) -> Option<DebrisFloorSample> {
        self.0.height(pos.x, pos.z).map(|height| DebrisFloorSample {
            height,
            normal: Vec3::Y,
        })
    }
}

/// One incoming intersection, with the normal of the actual impact primitive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisHit {
    /// Fraction of the segment in `[0, 1]`.
    pub fraction: f32,
    /// World-space intersection point.
    pub position: Vec3,
    /// Unit upward normal of the intersected surface.
    pub normal: Vec3,
    /// Stable primitive identifier for deterministic tie-breaking.
    pub surface_id: u64,
}

/// Infinite plane with an upward unit normal, suitable for exact segment sweeps.
#[derive(Clone, Copy, Debug)]
pub struct PlaneFloor {
    /// A point on the plane, in meters.
    pub point: Vec3,
    /// Unit upward normal (`y > 0`).
    pub normal: Vec3,
}
impl DebrisFloor for PlaneFloor {
    fn floor_at(&self, p: Vec3) -> Option<DebrisFloorSample> {
        let height = self.point.y
            - ((p.x - self.point.x) * self.normal.x + (p.z - self.point.z) * self.normal.z) / self.normal.y;
        Some(DebrisFloorSample {
            height,
            normal: self.normal,
        })
    }
    fn sweep(&self, from: Vec3, to: Vec3, _budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
        plane_hit(from, to, self.point, self.normal)
    }
}

/// Segment-plane intersection: `d = to - from`, `denom = dot(d,n)`,
/// `t = dot(point-from,n)/denom`, then `hit = from + d*t`, each scalar operation in f32.
/// Zero denominator is grazing; only strictly negative denominators are incoming.
fn plane_hit(from: Vec3, to: Vec3, point: Vec3, normal: Vec3) -> Result<Option<DebrisHit>, DebrisError> {
    let delta = to - from;
    let denom = delta.dot(normal);
    let distance = (point - from).dot(normal);
    if !denom.is_finite() || !distance.is_finite() {
        return Err(DebrisError::Overflow);
    }
    if denom >= 0.0 {
        return Ok(None);
    }
    let fraction = distance / denom;
    if !fraction.is_finite() {
        return Err(DebrisError::Overflow);
    }
    if !(0.0..=1.0).contains(&fraction) {
        return Ok(None);
    }
    Ok(Some(DebrisHit {
        fraction,
        position: from + delta.scale(fraction),
        normal,
        surface_id: 0,
    }))
}

/// Complete segment sweep through the source's overlapping triangles, with a delivered-primitive cap.
/// The source owns its search cost; rejected cells or acceleration nodes do not consume this cap.
/// Each candidate is intersected with its plane and accepted by three oriented edge tests.
/// Exact fraction ties choose the lowest triangle id; outgoing and tangent hits are excluded.
pub fn triangle_sweep<T: crate::geom::tri_source::TriangleSource + ?Sized>(
    source: &T,
    from: Vec3,
    to: Vec3,
    budget: u32,
) -> Result<Option<DebrisHit>, DebrisError> {
    let _span = tracing::trace_span!("debris_triangle_sweep", budget).entered();
    if [from, to]
        .iter()
        .any(|p| !p.x.is_finite() || !p.y.is_finite() || !p.z.is_finite())
    {
        return Err(DebrisError::InvalidInput);
    }
    let mut answer: Option<DebrisHit> = None;
    let mut visited = 0u32;
    let mut error = None;
    let bounds = Aabb {
        lower: from.min(to),
        upper: from.max(to),
    };
    source.visit_overlaps(bounds, &mut |tri| {
        if visited >= budget {
            error = Some(DebrisError::CollisionBudget);
            return false;
        }
        visited += 1;
        let [a, b, c] = tri.vertices;
        let cross = (b - a).cross(c - a);
        let length = cross.length();
        if !length.is_finite() {
            error = Some(DebrisError::Overflow);
            return false;
        }
        if length == 0.0 {
            return true;
        }
        let normal = cross.scale(1.0 / length);
        if normal.y <= 0.0 {
            return true;
        }
        match plane_hit(from, to, a, normal) {
            Err(e) => {
                error = Some(e);
                return false;
            }
            Ok(None) => {}
            Ok(Some(mut hit)) => {
                let p = hit.position;
                let edges = [
                    (b - a).cross(p - a).dot(normal),
                    (c - b).cross(p - b).dot(normal),
                    (a - c).cross(p - c).dot(normal),
                ];
                if edges.iter().any(|v| !v.is_finite()) {
                    error = Some(DebrisError::Overflow);
                    return false;
                }
                if edges.iter().all(|v| *v >= 0.0) {
                    hit.surface_id = u64::from(tri.id);
                    if answer.is_none_or(|old| {
                        hit.fraction < old.fraction
                            || (hit.fraction == old.fraction && hit.surface_id < old.surface_id)
                    }) {
                        answer = Some(hit);
                    }
                }
            }
        }
        true
    });
    match error {
        Some(e) => Err(e),
        None => Ok(answer),
    }
}

/// Concrete layered support/rest adapter with an explicit complete segment-query hook.
/// The hook must describe the same geometry, holes, displacement, and raw-grid rule as `query`.
/// Height-only callbacks cannot prove an entire swept segment clear.
pub struct FloorQueryAdapter<'a, Q: crate::query::floor::FloorQuery + ?Sized, S> {
    /// Shared layered floor provider.
    pub query: &'a Q,
    /// Layered selection or explicit raw-grid replay selection.
    pub rule: crate::query::floor::GroundRule,
    /// Maximum upward start-penetration recovery distance, in meters. Zero disables nearest-floor
    /// recovery. Positive values opt into the nearest floor above the start within this band.
    pub recovery_above: f32,
    /// Complete sweep `(ground_rule, from, to, primitive_budget)`, including surface identity and impact normal.
    pub sweep: S,
}
impl<Q, S> DebrisFloor for FloorQueryAdapter<'_, Q, S>
where
    Q: crate::query::floor::FloorQuery + ?Sized,
    S: Fn(crate::query::floor::GroundRule, Vec3, Vec3, u32) -> Result<Option<DebrisHit>, DebrisError>,
{
    fn floor_at(&self, p: Vec3) -> Option<DebrisFloorSample> {
        self.query
            .floor_with_rule([p.x, p.z], p.y, self.rule)
            .map(|s| DebrisFloorSample {
                height: s.y,
                normal: Vec3::new(s.normal[0], s.normal[1], s.normal[2]),
            })
    }
    fn recovery_floor(&self, p: Vec3) -> Option<DebrisFloorSample> {
        if self.recovery_above.is_finite()
            && self.recovery_above > 0.0
            && matches!(self.rule, crate::query::floor::GroundRule::Layered)
            && let Some(s) = self.query.nearest_floor([p.x, p.z], p.y)
            && s.y > p.y
            && s.y - p.y <= self.recovery_above
        {
            return Some(DebrisFloorSample {
                height: s.y,
                normal: Vec3::new(s.normal[0], s.normal[1], s.normal[2]),
            });
        }
        self.floor_at(p)
    }
    fn rest_floor(&self, x: f32, z: f32, y_ref: f32, hull_half_height: f32) -> Option<f32> {
        match self.rule {
            crate::query::floor::GroundRule::Layered => {
                self.query.rest_floor([x, z], y_ref, 2.0 * hull_half_height)
            }
            crate::query::floor::GroundRule::RawGrid => self.query.raw_ground([x, z]),
        }
        .map(|s| s.y)
    }
    fn sweep(&self, from: Vec3, to: Vec3, budget: u32) -> Result<Option<DebrisHit>, DebrisError> {
        (self.sweep)(self.rule, from, to, budget)
    }
}
