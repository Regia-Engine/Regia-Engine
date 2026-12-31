// SPDX-License-Identifier: MPL-2.0

//! Deterministic free-spot query for placing a character or dismounting beside a body (ADR-16861).
//!
//! Searches a caller-supplied slice of candidate plan offsets around `center`, returning the first
//! position that clears every non-excluded occupant disc and stays on the same constrained floor
//! (when `center` stands on a covered or gallery surface).
//!
//! # Operation order
//!
//! Every arithmetic operation is scalar `f32` in source order with no fused multiply-add; trig and
//! square roots use [`PinnedLibm`] (bit-identical across every Strict target):
//!
//! 1. Ask [`FreeSpotFloor::anchor_floor`] once at `center`.
//! 2. For each `offset` in `offsets` (in slice order):
//!    - Transform local XZ `offset` into world space around `center` at `yaw` via
//!      [`local_offset_to_world`]: `s = sin(yaw)`, `c = cos(yaw)`,
//!      `[center[0] + dx * c + dz * s, center[1], center[2] - dx * s + dz * c]`.
//!    - Check [`point_clear`]: every occupant whose `id != exclude_id` and that passes
//!      [`PairFilter::passes`] satisfies `sqrt((at.x - occ.x)^2 + (at.z - occ.z)^2) >= occ.radius + radius`.
//!    - When `anchor` is `Some(floor_y)`, check [`FreeSpotFloor::same_floor`].
//!    - Return the first candidate that passes both checks.
//! 3. In [`free_spot_or_fallback`], if no candidate passes: return `center` when `anchor` is
//!    `Some(_)`, or `local_offset_to_world(fallback_local_xz, center, yaw)` outdoors.

use crate::collide::response::hooks::{BodyLayers, PairFilter};
use crate::det_math::{DetMath, PinnedLibm};
use crate::hash::{Mix, StateHash};
use crate::query::floor::{FloorKind, FloorQuery};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

/// One existing body that can block a candidate free spot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FreeSpotOccupant {
    /// Stable identifier used with `exclude_id` so the querying body does not block itself.
    pub id: u64,
    /// World-space center position, meters (`[x, y, z]`).
    pub position: [f32; 3],
    /// Horizontal collision disc radius, meters.
    pub radius: f32,
    /// Collision layers checked by [`PairFilter`].
    pub layers: BodyLayers,
    /// Ticks since spawn, checked by [`PairFilter::min_age_ticks`].
    pub age_ticks: u64,
}

impl FreeSpotOccupant {
    /// Construct an occupant on all collision layers with maximum age.
    #[inline]
    #[must_use]
    pub const fn new(id: u64, position: [f32; 3], radius: f32) -> Self {
        Self {
            id,
            position,
            radius,
            layers: BodyLayers::ALL,
            age_ticks: u64::MAX,
        }
    }
}

impl StateHash for FreeSpotOccupant {
    fn hash_into(&self, mix: &mut Mix) {
        self.id.hash_into(mix);
        self.position.hash_into(mix);
        self.radius.hash_into(mix);
        self.layers.member.hash_into(mix);
        self.layers.collides.hash_into(mix);
        self.age_ticks.hash_into(mix);
    }
}

impl DetState for FreeSpotOccupant {
    const STATE_TAG: [u8; 8] = *b"fspotocc";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u64(self.id);
        w.f32(self.position[0]);
        w.f32(self.position[1]);
        w.f32(self.position[2]);
        w.f32(self.radius);
        w.u32(self.layers.member);
        w.u32(self.layers.collides);
        w.u64(self.age_ticks);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            id: r.u64()?,
            position: [r.f32()?, r.f32()?, r.f32()?],
            radius: r.f32()?,
            layers: BodyLayers {
                member: r.u32()?,
                collides: r.u32()?,
            },
            age_ticks: r.u64()?,
        })
    }
}

/// Floor continuity constraint for free-spot queries (keeps exits inside a gallery or on a deck).
pub trait FreeSpotFloor {
    /// If `center` stands over a constrained floor (such as a passage or raised deck), returns
    /// that floor's elevation in meters; returns `None` on open ground.
    fn anchor_floor(&self, center: [f32; 3]) -> Option<f32>;

    /// Returns `true` when candidate `at` stands on the same floor as `anchor` with horizontal
    /// margin for a capsule of `radius`.
    fn same_floor(&self, anchor: f32, at: [f32; 3], radius: f32) -> bool;
}

/// Floor constraint that accepts every candidate regardless of elevation or surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoFloorConstraint;

impl FreeSpotFloor for NoFloorConstraint {
    #[inline]
    fn anchor_floor(&self, _center: [f32; 3]) -> Option<f32> {
        None
    }

    #[inline]
    fn same_floor(&self, _anchor: f32, _at: [f32; 3], _radius: f32) -> bool {
        true
    }
}

/// Tolerance settings for checking whether a free-spot candidate stays on the same floor surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FloorBandParams {
    /// Maximum vertical height above a surface floor for `center` to count as anchored to it, meters.
    pub max_anchor_drop_m: f32,
    /// Extra horizontal inset past `radius` sampled in a 5-point cross around each candidate, meters.
    pub pad_extra_m: f32,
    /// Maximum elevation difference between a sample point's floor and the anchor floor, meters.
    pub band_m: f32,
}

impl FloorBandParams {
    /// Regia engine defaults: 6 m anchor drop, 0.25 m extra inset, 1.5 m vertical band.
    pub const REGIA: Self = Self {
        max_anchor_drop_m: 6.0,
        pad_extra_m: 0.25,
        band_m: 1.5,
    };

    /// Fixture values for compat contract verification (not an engine default).
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            max_anchor_drop_m: 8.0,
            pad_extra_m: 0.3,
            band_m: 2.0,
        }
    }
}

impl Default for FloorBandParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for FloorBandParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.max_anchor_drop_m.hash_into(mix);
        self.pad_extra_m.hash_into(mix);
        self.band_m.hash_into(mix);
    }
}

impl DetState for FloorBandParams {
    const STATE_TAG: [u8; 8] = *b"fspotbnd";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.max_anchor_drop_m);
        w.f32(self.pad_extra_m);
        w.f32(self.band_m);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            max_anchor_drop_m: r.f32()?,
            pad_extra_m: r.f32()?,
            band_m: r.f32()?,
        })
    }
}

/// [`FreeSpotFloor`] backed by any [`FloorQuery`]: anchors on [`FloorKind::Surface`] floors and
/// requires a 5-point cross around each candidate to remain within [`FloorBandParams::band_m`].
#[derive(Clone, Copy)]
pub struct LayeredFreeSpotFloor<'a> {
    floor: &'a dyn FloorQuery,
    params: FloorBandParams,
}

impl core::fmt::Debug for LayeredFreeSpotFloor<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LayeredFreeSpotFloor")
            .field("params", &self.params)
            .finish_non_exhaustive()
    }
}

impl<'a> LayeredFreeSpotFloor<'a> {
    /// Wrap `floor` with `params`.
    #[inline]
    #[must_use]
    pub fn new(floor: &'a dyn FloorQuery, params: FloorBandParams) -> Self {
        Self { floor, params }
    }

    /// The band parameters in use.
    #[inline]
    #[must_use]
    pub const fn params(&self) -> FloorBandParams {
        self.params
    }
}

impl FreeSpotFloor for LayeredFreeSpotFloor<'_> {
    fn anchor_floor(&self, center: [f32; 3]) -> Option<f32> {
        let sample = self.floor.floor_under([center[0], center[2]], center[1])?;
        (sample.kind == FloorKind::Surface && center[1] - sample.y < self.params.max_anchor_drop_m)
            .then_some(sample.y)
    }

    fn same_floor(&self, anchor: f32, at: [f32; 3], radius: f32) -> bool {
        let pad = radius + self.params.pad_extra_m;
        [[0.0, 0.0], [pad, 0.0], [-pad, 0.0], [0.0, pad], [0.0, -pad]]
            .iter()
            .all(|[dx, dz]| {
                self.floor
                    .nearest_floor([at[0] + dx, at[2] + dz], anchor)
                    .is_some_and(|s| {
                        s.kind == FloorKind::Surface && (s.y - anchor).abs() < self.params.band_m
                    })
            })
    }
}

/// Parameters for generating concentric dismount / free-spot offset rings around a body.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FreeSpotRingParams {
    /// Extra radial clearance beyond `base_radius_m + radius_m` for the innermost ring, meters.
    pub clearance_m: f32,
    /// Additional radii added to `out` for the two 8-way outer rings, meters.
    pub extra_rings_m: [f32; 2],
    /// Additional radius added to `out` for the outdoor left-side fallback when all rings are full, meters.
    pub fallback_extra_m: f32,
    /// Floor continuity parameters.
    pub floor_band: FloorBandParams,
    /// Shared pair filter applied against occupants.
    pub filter: PairFilter,
}

impl FreeSpotRingParams {
    /// Regia engine defaults (distinct from the compat fixture values).
    pub const REGIA: Self = Self {
        clearance_m: 1.5,
        extra_rings_m: [3.0, 6.0],
        fallback_extra_m: 10.0,
        floor_band: FloorBandParams::REGIA,
        filter: PairFilter {
            layer_mask: u32::MAX,
            min_age_ticks: 0,
        },
    };

    /// Fixture values for compat contract verification (not an engine default).
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            clearance_m: 2.0,
            extra_rings_m: [4.0, 8.0],
            fallback_extra_m: 12.0,
            floor_band: FloorBandParams::compat_fixture(),
            filter: PairFilter {
                layer_mask: u32::MAX,
                min_age_ticks: 0,
            },
        }
    }

    /// Build the 19 local XZ candidate offsets around a body of radius `base_radius_m` for a
    /// capsule of `radius_m`: 3 tight cardinal offsets (left, right, aft) followed by two 8-way
    /// rings expanded by [`Self::extra_rings_m`].
    #[must_use]
    pub fn ring_offsets(&self, base_radius_m: f32, radius_m: f32) -> [[f32; 2]; 19] {
        const D: f32 = core::f32::consts::FRAC_1_SQRT_2;
        const FIRST: [[f32; 2]; 3] = [[-1.0, 0.0], [1.0, 0.0], [0.0, -1.0]];
        const WIDE: [[f32; 2]; 8] = [
            [-1.0, 0.0],
            [1.0, 0.0],
            [-D, -D],
            [D, -D],
            [0.0, -1.0],
            [-D, D],
            [D, D],
            [0.0, 1.0],
        ];
        let out = base_radius_m + radius_m + self.clearance_m;
        let mut offsets = [[0.0; 2]; 19];
        let r0 = out + 0.0;
        let mut idx = 0usize;
        for [x, z] in FIRST {
            offsets[idx] = [x * r0, z * r0];
            idx += 1;
        }
        for extra in self.extra_rings_m {
            let r = out + extra;
            for [x, z] in WIDE {
                offsets[idx] = [x * r, z * r];
                idx += 1;
            }
        }
        offsets
    }

    /// Local XZ fallback offset outdoors when every ring candidate is blocked.
    #[must_use]
    pub fn fallback_offset(&self, base_radius_m: f32, radius_m: f32) -> [f32; 2] {
        let out = base_radius_m + radius_m + self.clearance_m;
        [-(out + self.fallback_extra_m), 0.0]
    }
}

impl Default for FreeSpotRingParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for FreeSpotRingParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.clearance_m.hash_into(mix);
        self.extra_rings_m.hash_into(mix);
        self.fallback_extra_m.hash_into(mix);
        self.floor_band.hash_into(mix);
        self.filter.hash_into(mix);
    }
}

impl DetState for FreeSpotRingParams {
    const STATE_TAG: [u8; 8] = *b"fspotrng";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.clearance_m);
        w.f32(self.extra_rings_m[0]);
        w.f32(self.extra_rings_m[1]);
        w.f32(self.fallback_extra_m);
        self.floor_band.save(w);
        self.filter.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            clearance_m: r.f32()?,
            extra_rings_m: [r.f32()?, r.f32()?],
            fallback_extra_m: r.f32()?,
            floor_band: FloorBandParams::load(r)?,
            filter: PairFilter::load(r)?,
        })
    }
}

/// Transform a local XZ offset (`+Z` forward, `+X` right) around `center` by `yaw` (radians) into
/// world space (`y` equals `center[1]`).
#[inline]
#[must_use]
pub fn local_offset_to_world(local_xz: [f32; 2], center: [f32; 3], yaw: f32) -> [f32; 3] {
    let s = DetMath::sin(&PinnedLibm, yaw);
    let c = DetMath::cos(&PinnedLibm, yaw);
    [
        center[0] + local_xz[0] * c + local_xz[1] * s,
        center[1],
        center[2] - local_xz[0] * s + local_xz[1] * c,
    ]
}

/// Returns `true` when no non-excluded, filter-passing occupant overlaps a disc of `radius` at `at`
/// in the XZ plane.
#[must_use]
pub fn point_clear(
    at: [f32; 3],
    radius: f32,
    occupants: &[FreeSpotOccupant],
    exclude_id: Option<u64>,
    filter: PairFilter,
    query_layers: BodyLayers,
    query_age_ticks: u64,
) -> bool {
    !occupants.iter().any(|e| {
        exclude_id != Some(e.id) && filter.passes(query_layers, e.layers, query_age_ticks, e.age_ticks) && {
            let dx = at[0] - e.position[0];
            let dz = at[2] - e.position[2];
            DetMath::sqrt(&PinnedLibm, dx * dx + dz * dz) < e.radius + radius
        }
    })
}

/// Find the first world-axis offset in `offsets` around `center` that clears every occupant in
/// `occupants` for a capsule of `radius` and satisfies `floor`.
///
/// Returns `None` when every offset is blocked or off the anchored floor.
#[must_use]
pub fn free_spot<F: FreeSpotFloor + ?Sized>(
    center: [f32; 3],
    offsets: &[[f32; 2]],
    radius: f32,
    occupants: &[FreeSpotOccupant],
    floor: &F,
) -> Option<[f32; 3]> {
    free_spot_oriented(
        center,
        0.0,
        offsets,
        radius,
        occupants,
        None,
        PairFilter::default(),
        BodyLayers::ALL,
        u64::MAX,
        floor,
    )
}

/// Find the first local-frame offset in `offsets` rotated by `yaw` around `center` that is clear of
/// non-excluded, filter-passing `occupants` for `radius` and satisfies `floor`.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit pure inputs keep the free-spot query stateless and deterministic"
)]
#[must_use]
pub fn free_spot_oriented<F: FreeSpotFloor + ?Sized>(
    center: [f32; 3],
    yaw: f32,
    offsets: &[[f32; 2]],
    radius: f32,
    occupants: &[FreeSpotOccupant],
    exclude_id: Option<u64>,
    filter: PairFilter,
    query_layers: BodyLayers,
    query_age_ticks: u64,
    floor: &F,
) -> Option<[f32; 3]> {
    let anchor = floor.anchor_floor(center);
    for &offset in offsets {
        let at = local_offset_to_world(offset, center, yaw);
        if point_clear(
            at,
            radius,
            occupants,
            exclude_id,
            filter,
            query_layers,
            query_age_ticks,
        ) && anchor.is_none_or(|g| floor.same_floor(g, at, radius))
        {
            return Some(at);
        }
    }
    None
}

/// Like [`free_spot_oriented`], returning a deterministic fallback when every candidate fails:
/// `center` if anchored on a constrained floor, or `local_offset_to_world(fallback_local_xz,
/// center, yaw)` outdoors.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit pure inputs keep the free-spot query stateless and deterministic"
)]
#[must_use]
pub fn free_spot_or_fallback<F: FreeSpotFloor + ?Sized>(
    center: [f32; 3],
    yaw: f32,
    offsets: &[[f32; 2]],
    fallback_local_xz: [f32; 2],
    radius: f32,
    occupants: &[FreeSpotOccupant],
    exclude_id: Option<u64>,
    filter: PairFilter,
    query_layers: BodyLayers,
    query_age_ticks: u64,
    floor: &F,
) -> [f32; 3] {
    let anchor = floor.anchor_floor(center);
    for &offset in offsets {
        let at = local_offset_to_world(offset, center, yaw);
        if point_clear(
            at,
            radius,
            occupants,
            exclude_id,
            filter,
            query_layers,
            query_age_ticks,
        ) && anchor.is_none_or(|g| floor.same_floor(g, at, radius))
        {
            return at;
        }
    }
    if anchor.is_some() {
        return center;
    }
    local_offset_to_world(fallback_local_xz, center, yaw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_offsets_have_expected_order_and_radii() {
        let params = FreeSpotRingParams::compat_fixture();
        let offsets = params.ring_offsets(2.5, 0.35);
        // out = 2.5 + 0.35 + 2.0 = 4.85
        assert_eq!(offsets[0][0].to_bits(), (-4.85f32).to_bits());
        assert_eq!(offsets[0][1].to_bits(), 0.0f32.to_bits());
        assert_eq!(offsets[1][0].to_bits(), 4.85f32.to_bits());
        assert_eq!(offsets[2][1].to_bits(), (-4.85f32).to_bits());
        // First wide ring (index 3) is left at out + 4.0 = 8.85.
        assert_eq!(offsets[3][0].to_bits(), (-8.85f32).to_bits());
        // Second wide ring (index 11) is left at out + 8.0 = 12.85.
        assert_eq!(offsets[11][0].to_bits(), (-12.85f32).to_bits());
        // Fallback outdoors is left at out + 12.0 = 16.85.
        assert_eq!(
            params.fallback_offset(2.5, 0.35)[0].to_bits(),
            (-16.85f32).to_bits()
        );
    }

    #[test]
    fn point_clear_checks_strict_less_than_sum_of_radii() {
        let occ = [FreeSpotOccupant::new(1, [0.0, 0.0, 0.0], 2.0)];
        // Exactly tangent (distance == 2.5) is clear.
        assert!(point_clear(
            [2.5, 0.0, 0.0],
            0.5,
            &occ,
            None,
            PairFilter::default(),
            BodyLayers::ALL,
            u64::MAX,
        ));
        // Inside by 1e-4 is blocked.
        assert!(!point_clear(
            [2.4999, 0.0, 0.0],
            0.5,
            &occ,
            None,
            PairFilter::default(),
            BodyLayers::ALL,
            u64::MAX,
        ));
    }
}
