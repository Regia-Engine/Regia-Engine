// SPDX-License-Identifier: MPL-2.0
//! The voxel side of the world queries (spec 122 § 11.3): the field's column crossings, its first solid point on a
//! segment and its disc probe, each clipped to the volumes' domain rectangles, in the meters the static queries use.
//!
//! The field answers in integers. A height leaves as `mm_to_m(0, y_mm)`, a fraction as `t_q32 / 2^32`, so the
//! answer's bits follow from the integers alone.

use regia_voxel_core::{CrossingBuf, CrossingKind, VoxelField};

use crate::edit::GeomState;
use crate::query::{Push, SurfaceKind};
use crate::query_segment::SegmentHit;
use crate::voxel_domains::Domain;
use crate::{WorldGeom, m_to_mm, mm_to_m};

/// One crossing of the field's surface with a vertical line.
#[derive(Clone, Copy, Debug)]
pub(crate) struct VoxelCrossing {
    /// Height, meters.
    pub(crate) y: f32,
    /// Solid below and air above; otherwise the underside of solid.
    pub(crate) floor: bool,
    /// The solid side's material.
    pub(crate) material: u8,
    /// The surface normal, not normalized. Its height part is never 0.
    pub(crate) n: [f32; 3],
}

/// Beyond this many meters from the origin a segment's end is cut back before it is rounded to `i32` millimeters
/// (which hold 2 147 km).
const FAR_M: f32 = 2_000_000.0;

impl WorldGeom {
    /// The field the queries read: the state's, or the loaded one for a state made without a field (a state of the
    /// same map from a geometry loaded without it).
    fn query_field<'a>(&'a self, state: &'a GeomState) -> Option<&'a VoxelField> {
        state.voxels().or_else(|| self.voxels())
    }

    /// Every crossing of the field over a point inside a domain rectangle, ascending height. Returns whether the
    /// column had more crossings than the buffer holds.
    pub(crate) fn voxel_crossings(
        &self,
        state: &GeomState,
        x: f32,
        z: f32,
        mut each: impl FnMut(VoxelCrossing),
    ) -> bool {
        let Some(domain) = self.domains.at(x, z) else {
            return false;
        };
        let Some(field) = self.query_field(state) else {
            return false;
        };
        let mut buf = CrossingBuf::new();
        // The rectangle is inside the box, so the only errors (an unknown volume, a point outside) do not occur.
        if field.column(domain.id, m_to_mm(x), m_to_mm(z), &mut buf).is_err() {
            return false;
        }
        for c in buf.as_slice() {
            each(VoxelCrossing {
                y: mm_to_m(0, c.y_mm),
                floor: c.kind == CrossingKind::Floor,
                material: c.material.0,
                n: c.gradient.map(|v| v as f32),
            });
        }
        buf.overflowed()
    }

    /// Merges the field's first solid point of `from -> from + d` into `best`: it stands only when it comes strictly
    /// before the static hit.
    pub(crate) fn voxel_segment(
        &self,
        state: &GeomState,
        from: [f32; 3],
        to: [f32; 3],
        d: [f32; 3],
        best: &mut Option<SegmentHit>,
    ) {
        if self.domains.list().is_empty() {
            return;
        }
        let Some(field) = self.query_field(state) else {
            return;
        };
        let far = from.iter().chain(&to).any(|v| v.abs() > FAR_M);
        for domain in self.domains.list() {
            let hit = if far {
                far_segment(field, domain, from, to)
            } else {
                first_solid(field, domain, from.map(m_to_mm), to.map(m_to_mm))
            };
            let Some(t) = hit.map(|t| t as f32) else {
                continue;
            };
            if best.is_none_or(|b| t < b.t) {
                *best = Some(SegmentHit {
                    t,
                    point: [from[0] + d[0] * t, from[1] + d[1] * t, from[2] + d[2] * t],
                    kind: SurfaceKind::Voxel,
                    tri: None,
                });
            }
        }
    }

    /// Pushes a disc the static walls have already pushed out of the field's solid, in every domain it reaches.
    /// `band` is the disc's height range `[lo, hi]`, meters. A disc no probe touches keeps its center's bits.
    pub(crate) fn voxel_push(&self, state: &GeomState, radius: f32, band: [f32; 2], push: &mut Push) {
        if self.domains.list().is_empty() {
            return;
        }
        let Some(field) = self.query_field(state) else {
            return;
        };
        let (radius_mm, band_mm) = (m_to_mm(radius), band.map(m_to_mm));
        for domain in self.domains.list() {
            let center = push.xz.map(m_to_mm);
            let reach = i64::from(radius_mm);
            let near = (0..2).all(|a| {
                let c = i64::from(center[a]);
                c + reach >= domain.rect.min_mm[a] && c - reach < domain.rect.max_mm[a]
            });
            if !near || i64::from(band_mm[1]) < domain.y_mm[0] || i64::from(band_mm[0]) > domain.y_mm[1] {
                continue;
            }
            let at = [center[0], 0, center[1]];
            let Ok(probe) = field.probe_disc(domain.id, at, radius_mm, band_mm, Some(domain.clip_mm()))
            else {
                continue;
            };
            if probe.contacts > 0 {
                push.xz = probe.xz_mm.map(|v| mm_to_m(0, v));
                push.contacts = push.contacts.saturating_add(probe.contacts);
            }
        }
    }
}

/// The fraction of `from -> to` at the field's first solid point inside the domain.
fn first_solid(field: &VoxelField, domain: &Domain, from: [i32; 3], to: [i32; 3]) -> Option<f64> {
    let hit = field
        .segment(domain.id, from, to, Some(domain.clip_mm()))
        .ok()??;
    // At most 2^32, exact in f64.
    Some(hit.t_q32 as f64 / 4_294_967_296.0)
}

/// [`first_solid`] of a segment with an end beyond the millimeter range: the part inside the domain's box, grown by
/// one metre, is searched, and its fraction is mapped back.
fn far_segment(field: &VoxelField, domain: &Domain, from: [f32; 3], to: [f32; 3]) -> Option<f64> {
    let (a, b) = (from.map(f64::from), to.map(f64::from));
    let lo = [domain.rect.min_mm[0], domain.y_mm[0], domain.rect.min_mm[1]];
    let hi = [domain.rect.max_mm[0], domain.y_mm[1], domain.rect.max_mm[1]];
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    for axis in 0..3 {
        let (lo, hi) = (lo[axis] as f64 / 1000.0 - 1.0, hi[axis] as f64 / 1000.0 + 1.0);
        let d = b[axis] - a[axis];
        if d == 0.0 {
            if a[axis] < lo || a[axis] > hi {
                return None;
            }
            continue;
        }
        let (u, v) = ((lo - a[axis]) / d, (hi - a[axis]) / d);
        let (enter, leave) = if u < v { (u, v) } else { (v, u) };
        if enter > t0 {
            t0 = enter;
        }
        if leave < t1 {
            t1 = leave;
        }
    }
    if t0 > t1 {
        return None;
    }
    let at = |t: f64| -> [i32; 3] { std::array::from_fn(|i| m_to_mm((a[i] + (b[i] - a[i]) * t) as f32)) };
    first_solid(field, domain, at(t0), at(t1)).map(|t| t0 + (t1 - t0) * t)
}
