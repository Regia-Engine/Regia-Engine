// SPDX-License-Identifier: MPL-2.0

//! Grid-based on-foot character controller implementing
//! [`regia_phys_core::character::CharacterStep`] (ADR-16861).
//!
//! [`regia_phys_core::character::CapsuleStep`] stays the default character step. [`GridFootStep`]
//! is the compat variant over stamped support grids ([`crate::compat::onfoot::PilotGrid`] and
//! [`crate::support_grid::CookedSupportGrid`]), oriented hull boxes, wall rings, static blocker
//! boxes and spatially bucketed sphere colliders ([`SphereBuckets`]).
//!
//! # Operation order of [`CharacterStep::step`]
//!
//! Every arithmetic operation is scalar `f32` in source order with no fused multiply-add,
//! square roots and trig through [`regia_detsim::math`] and sign-safe extrema through
//! [`regia_detsim::float`]:
//!
//! 1. **Time check:** a non-finite or non-positive `dt` skips the step unchanged.
//! 2. **Air / jetpack hook (optional):** when an [`GridFootAirHook`] is installed, calls it with
//!    `params.airless_thrust` and `world.airless` and stores its updated velocity. Without a hook,
//!    holding `input.thrust` in vacuum under [`AirlessThrust::Refuse`] sets `thrust_refused`.
//! 3. **Obstacle discs (optional):** when `world.discs` is non-empty, runs
//!    [`DiscPushSolver`] against those hull/wreck discs (treated as fixed obstacles, filtered by
//!    [`FootParams::filter`], floor bands and airborne clearance) so a standalone character stops
//!    against hulls and wrecks. Skipped with zero arithmetic when `world.discs` is empty.
//! 4. **Horizontal resolution:**
//!    - With `input.delta_xz == [0.0, 0.0]` (in-place collision pass):
//!      1. **Buildings** in slice order (filtered by `params.filter` and floor bands): if the
//!         building has a non-empty [`PilotGrid`], transforms to building-local XZ, runs
//!         `grid.slide_with`, and transforms back; otherwise pushes out of its door-notched wall
//!         ring via `push_out_of_wall_ring_with`.
//!      2. **Hull boxes** in slice order (filtered by `params.filter`, floor bands and airborne
//!         clearance `|feet_y - center.y| > airborne_clear_static_m`): pushes out via
//!         `push_out_of_hull_box_with_skin`.
//!      3. **World support grid and loose/fixed boxes:** runs `slide_move_with` at `(x, z)`.
//!      4. **Sphere buckets:** when `world.spheres` is `Some`, runs [`SphereBuckets::push_out`]
//!         (up to 3 passes, total move capped at `push_cap_m`).
//!      5. **Velocity projection:** when `|x - old_x| + |z - old_z| > 1e-3` and the squared push
//!         length exceeds `1e-8`, removes the inward horizontal velocity component along the push
//!         normal.
//!    - With non-zero `input.delta_xz`: sweeps `(from -> from + delta_xz)` through the world grid
//!      and boxes first, then applies buildings, hull boxes, any post-push world re-slide, sphere
//!      buckets and velocity projection.
//! 5. **Vertical floor stick (when `input.stick_floor && !state.airborne`):** samples the base
//!    floor from `world.base_floor_override` or `world.floor` with `world.ground_rule`, then runs
//!    the exact vertical support clamp (`step_up_m` / `step_down_m`) over `world_grid` and boxes.

use std::collections::BTreeMap;

use regia_detsim::float::det_min;
use regia_detsim::math;
use regia_phys_core::arena::EntityId;
use regia_phys_core::character::{AirlessThrust, CharacterStep};
use regia_phys_core::collide::response::disc::{
    DiscBody, DiscFloorRule, DiscPushParams, DiscPushSolver, DiscRole,
};
use regia_phys_core::collide::response::hooks::{BodyLayers, PairFilter};
use regia_phys_core::collide::response::record::ContactRecord;
use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::query::floor::{FloorQuery, GroundRule};
use regia_phys_core::query::free_spot::{FloorBandParams, FreeSpotFloor};
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter};

use crate::column_floor::SupportShapes;
use crate::compat::onfoot::{
    BUILDING_WALL_M, Blocker, CELL_M, OnFootParams, PILOT_SKIN_M, PILOT_STEP_DOWN_M, PILOT_STEP_M, PilotGrid,
    accept_support_with, local_to_world, push_out_of_hull_box_with_skin, push_out_of_wall_ring_with,
    resolve_feet_vertical_with, resolve_feet_with, slide_move_with, slide_move_with_scratch, world_to_local,
};
use crate::compat::sampler::{FloorSurface, TerrainSampler};
use crate::compat::state::TunnelsState;

/// Default extra bucketing reach around each sphere collider, metres.
pub const DEFAULT_SPHERE_BUCKET_MARGIN_M: f32 = 1.0;

/// The most `(sphere, bucket)` pairs one [`SphereBuckets`] stores. A set over it (a sphere thousands of
/// buckets wide, or a tiny bucket) keeps no buckets, and every query tests every sphere.
pub const MAX_SPHERE_BUCKET_ENTRIES: u64 = 1 << 22;

/// Which character controller variant a host selects. [`CharacterStepVariant::Capsule`] is the
/// default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CharacterStepVariant {
    /// D5's swept capsule step ([`regia_phys_core::character::CapsuleStep`]), the default.
    #[default]
    Capsule,
    /// The stamped-grid on-foot step ([`GridFootStep`]), for hosts needing bit-identical grid
    /// footing and rock-sphere push-out.
    GridFoot,
}

impl StateHash for CharacterStepVariant {
    fn hash_into(&self, mix: &mut Mix) {
        (*self as u8).hash_into(mix);
    }
}

impl DetState for CharacterStepVariant {
    const STATE_TAG: [u8; 8] = *b"chstepvr";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(*self as u8);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Capsule),
            1 => Ok(Self::GridFoot),
            v => Err(DetStateError::bad_value(format_args!(
                "character step variant {v}"
            ))),
        }
    }
}

/// Parameters of [`GridFootStep`]. [`Default`] is [`FootParams::REGIA`];
/// [`FootParams::compat_fixture`] holds the compat contract fixture values.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootParams {
    /// Foot capsule radius, metres.
    pub radius_m: f32,
    /// Extra skin clearance outside walls, boxes and spheres, metres.
    pub skin_m: f32,
    /// Maximum vertical rise stepped onto, metres.
    pub step_up_m: f32,
    /// Maximum vertical drop feet stick to, metres.
    pub step_down_m: f32,
    /// Support-grid cell edge length, metres.
    pub cell_m: f32,
    /// Maximum distance [`SphereBuckets::push_out`] moves a character in one call, metres.
    pub push_cap_m: f32,
    /// Spatial bucket edge length for [`SphereBuckets`], metres.
    pub bucket_m: f32,
    /// Standing character height from feet to head, metres.
    pub height_m: f32,
    /// Clear personnel door width for wall rings, metres.
    pub door_width_m: f32,
    /// Fallback wall-ring radius when a building has no door socket, metres.
    pub building_radius_m: f32,
    /// Wall ring thickness for buildings without a stamped grid, metres.
    pub building_wall_m: f32,
    /// Vertical band extent below body origin for floor separation, metres.
    pub body_band_below_m: f32,
    /// Vertical band extent above a character or hull origin for floor separation, metres.
    pub body_band_above_m: f32,
    /// Vertical band extent above a building origin for floor separation, metres.
    pub building_band_above_m: f32,
    /// Vertical clearance past which an airborne character passes over static hull boxes, metres.
    pub airborne_clear_static_m: f32,
    /// What an air/jetpack hook does in a vacuum ([`AirlessThrust::Refuse`] or
    /// [`AirlessThrust::Rocket`]).
    pub airless_thrust: AirlessThrust,
    /// Shared pair filter (layers and spawn-age grace) applied to buildings, hull boxes and discs.
    pub filter: PairFilter,
}

impl FootParams {
    /// Regia's own defaults: 0.30 m radius, 0.03 m skin, 0.30 m step up/down, 0.50 m grid cells,
    /// 0.40 m sphere push cap, 12.0 m sphere buckets, 1.80 m height, 1.00 m door width, 8.0 m
    /// building rim, 1.0 m wall ring, 3/5/30 m floor bands, 10 m airborne static clear,
    /// [`AirlessThrust::Refuse`].
    pub const REGIA: Self = Self {
        radius_m: 0.30,
        skin_m: 0.03,
        step_up_m: 0.30,
        step_down_m: 0.30,
        cell_m: 0.50,
        push_cap_m: 0.40,
        bucket_m: 12.0,
        height_m: 1.80,
        door_width_m: 1.00,
        building_radius_m: 8.0,
        building_wall_m: 1.0,
        body_band_below_m: 3.0,
        body_band_above_m: 5.0,
        building_band_above_m: 30.0,
        airborne_clear_static_m: 10.0,
        airless_thrust: AirlessThrust::Refuse,
        filter: PairFilter {
            layer_mask: u32::MAX,
            min_age_ticks: 0,
        },
    };

    /// Fixture values for compat contract C12 (not an engine default).
    #[must_use]
    pub const fn compat_fixture() -> Self {
        Self {
            radius_m: 0.35,
            skin_m: PILOT_SKIN_M,
            step_up_m: PILOT_STEP_M,
            step_down_m: PILOT_STEP_DOWN_M,
            cell_m: CELL_M,
            push_cap_m: 0.5,
            bucket_m: 16.0,
            height_m: 1.85,
            door_width_m: 1.10,
            building_radius_m: 9.0,
            building_wall_m: BUILDING_WALL_M,
            body_band_below_m: 4.0,
            body_band_above_m: 6.0,
            building_band_above_m: 40.0,
            airborne_clear_static_m: 12.0,
            airless_thrust: AirlessThrust::Rocket,
            filter: PairFilter {
                layer_mask: u32::MAX,
                min_age_ticks: 0,
            },
        }
    }

    /// View the human-scale fields as [`OnFootParams`] for `compat::onfoot` helpers.
    #[inline]
    #[must_use]
    pub const fn on_foot_params(&self) -> OnFootParams {
        OnFootParams {
            capsule_radius_m: self.radius_m,
            height_m: self.height_m,
            door_width_m: self.door_width_m,
            building_radius_m: self.building_radius_m,
        }
    }
}

impl Default for FootParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for FootParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.radius_m.hash_into(mix);
        self.skin_m.hash_into(mix);
        self.step_up_m.hash_into(mix);
        self.step_down_m.hash_into(mix);
        self.cell_m.hash_into(mix);
        self.push_cap_m.hash_into(mix);
        self.bucket_m.hash_into(mix);
        self.height_m.hash_into(mix);
        self.door_width_m.hash_into(mix);
        self.building_radius_m.hash_into(mix);
        self.building_wall_m.hash_into(mix);
        self.body_band_below_m.hash_into(mix);
        self.body_band_above_m.hash_into(mix);
        self.building_band_above_m.hash_into(mix);
        self.airborne_clear_static_m.hash_into(mix);
        let airless_tag: u8 = match self.airless_thrust {
            AirlessThrust::Refuse => 0,
            AirlessThrust::Rocket => 1,
        };
        airless_tag.hash_into(mix);
        self.filter.hash_into(mix);
    }
}

impl DetState for FootParams {
    const STATE_TAG: [u8; 8] = *b"gfootprm";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for v in [
            self.radius_m,
            self.skin_m,
            self.step_up_m,
            self.step_down_m,
            self.cell_m,
            self.push_cap_m,
            self.bucket_m,
            self.height_m,
            self.door_width_m,
            self.building_radius_m,
            self.building_wall_m,
            self.body_band_below_m,
            self.body_band_above_m,
            self.building_band_above_m,
            self.airborne_clear_static_m,
        ] {
            w.f32(v);
        }
        w.u8(match self.airless_thrust {
            AirlessThrust::Refuse => 0,
            AirlessThrust::Rocket => 1,
        });
        self.filter.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            radius_m: r.f32()?,
            skin_m: r.f32()?,
            step_up_m: r.f32()?,
            step_down_m: r.f32()?,
            cell_m: r.f32()?,
            push_cap_m: r.f32()?,
            bucket_m: r.f32()?,
            height_m: r.f32()?,
            door_width_m: r.f32()?,
            building_radius_m: r.f32()?,
            building_wall_m: r.f32()?,
            body_band_below_m: r.f32()?,
            body_band_above_m: r.f32()?,
            building_band_above_m: r.f32()?,
            airborne_clear_static_m: r.f32()?,
            airless_thrust: match r.u8()? {
                0 => AirlessThrust::Refuse,
                1 => AirlessThrust::Rocket,
                t => return Err(DetStateError::bad_value(format_args!("airless thrust {t}"))),
            },
            filter: PairFilter::load(r)?,
        })
    }
}

/// One static sphere collider (such as a scatter rock). `y + r` is the top and `r` the XZ radius.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SphereCollider {
    /// Center X, metres.
    pub x: f32,
    /// Center Y, metres.
    pub y: f32,
    /// Center Z, metres.
    pub z: f32,
    /// Radius, metres.
    pub r: f32,
}

impl SphereCollider {
    /// Elevation of the top of the sphere (`y + r`), metres.
    #[inline]
    #[must_use]
    pub fn top(&self) -> f32 {
        self.y + self.r
    }
}

impl StateHash for SphereCollider {
    fn hash_into(&self, mix: &mut Mix) {
        self.x.hash_into(mix);
        self.y.hash_into(mix);
        self.z.hash_into(mix);
        self.r.hash_into(mix);
    }
}

impl DetState for SphereCollider {
    const STATE_TAG: [u8; 8] = *b"sphrcoll";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.x);
        w.f32(self.y);
        w.f32(self.z);
        w.f32(self.r);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            x: r.f32()?,
            y: r.f32()?,
            z: r.f32()?,
            r: r.f32()?,
        })
    }
}

/// Spatially bucketed sphere colliders for on-foot push-out.
///
/// Spheres are sorted by a total IEEE bit-pattern key `(x, z, y, r)` and indexed into a
/// `BTreeMap` of square XZ buckets of side `bucket_m`, so input order never changes push order.
/// Loading sphere files stays in the host game.
#[derive(Clone, Debug, PartialEq)]
pub struct SphereBuckets {
    /// Bucket edge length, metres.
    pub bucket_m: f32,
    /// Extra bucketing margin added to each sphere radius, metres. A body whose `radius_m + skin_m` is
    /// over it tests every sphere instead of one bucket, so give wide bodies a margin that covers them.
    pub bucket_margin_m: f32,
    /// Maximum push distance per call, metres.
    pub push_cap_m: f32,
    spheres: Vec<SphereCollider>,
    buckets: BTreeMap<(i32, i32), Vec<u32>>,
    /// False when the set is over [`MAX_SPHERE_BUCKET_ENTRIES`] and `buckets` is empty.
    bucketed: bool,
}

impl Default for SphereBuckets {
    fn default() -> Self {
        Self::empty(FootParams::REGIA.bucket_m, FootParams::REGIA.push_cap_m)
    }
}

#[inline]
fn sphere_bucket_index(v: f32, bucket_m: f32) -> i32 {
    (v / bucket_m).floor() as i32
}

fn sphere_order_key(s: &SphereCollider) -> [u32; 4] {
    let key = |v: f32| {
        let bits = v.to_bits();
        if bits >> 31 == 1 {
            !bits
        } else {
            bits | 0x8000_0000
        }
    };
    [key(s.x), key(s.z), key(s.y), key(s.r)]
}

impl SphereBuckets {
    /// An empty sphere bucket set with `bucket_m` and `push_cap_m`.
    #[must_use]
    pub fn empty(bucket_m: f32, push_cap_m: f32) -> Self {
        Self::with_margin(Vec::new(), bucket_m, DEFAULT_SPHERE_BUCKET_MARGIN_M, push_cap_m)
    }

    /// Sort, deduplicate, and bucket `spheres` with `bucket_m`, `push_cap_m`, and
    /// [`DEFAULT_SPHERE_BUCKET_MARGIN_M`]. Non-finite or non-positive-radius spheres are dropped.
    #[must_use]
    pub fn new(spheres: Vec<SphereCollider>, bucket_m: f32, push_cap_m: f32) -> Self {
        Self::with_margin(spheres, bucket_m, DEFAULT_SPHERE_BUCKET_MARGIN_M, push_cap_m)
    }

    /// Build [`SphereBuckets`] sized by [`FootParams::bucket_m`] and [`FootParams::push_cap_m`].
    #[must_use]
    pub fn from_params(spheres: Vec<SphereCollider>, params: &FootParams) -> Self {
        Self::new(spheres, params.bucket_m, params.push_cap_m)
    }

    /// Like [`Self::new`] with an explicit `bucket_margin_m`.
    #[must_use]
    pub fn with_margin(
        mut spheres: Vec<SphereCollider>,
        bucket_m: f32,
        bucket_margin_m: f32,
        push_cap_m: f32,
    ) -> Self {
        let bucket_m = if bucket_m.is_finite() && bucket_m > 0.0 {
            bucket_m
        } else {
            FootParams::REGIA.bucket_m
        };
        let bucket_margin_m = if bucket_margin_m.is_finite() && bucket_margin_m >= 0.0 {
            bucket_margin_m
        } else {
            DEFAULT_SPHERE_BUCKET_MARGIN_M
        };
        let push_cap_m = if push_cap_m.is_finite() && push_cap_m >= 0.0 {
            push_cap_m
        } else {
            FootParams::REGIA.push_cap_m
        };
        spheres.retain(|s| {
            s.x.is_finite() && s.y.is_finite() && s.z.is_finite() && s.r.is_finite() && s.r > 0.0
        });
        spheres.sort_by_key(sphere_order_key);
        spheres.dedup();
        let covered = |s: &SphereCollider| {
            let reach = s.r + bucket_margin_m;
            [s.x, s.z].map(|v| {
                (
                    sphere_bucket_index(v - reach, bucket_m),
                    sphere_bucket_index(v + reach, bucket_m),
                )
            })
        };
        let entries = spheres.iter().fold(0u64, |sum, s| {
            let [nx, nz] = covered(s).map(|(lo, hi)| u64::from(hi.abs_diff(lo)) + 1);
            sum.saturating_add(nx.saturating_mul(nz))
        });
        let bucketed = entries <= MAX_SPHERE_BUCKET_ENTRIES;
        let mut buckets: BTreeMap<(i32, i32), Vec<u32>> = BTreeMap::new();
        if bucketed {
            for (index, s) in spheres.iter().enumerate() {
                let [(x0, x1), (z0, z1)] = covered(s);
                for bz in z0..=z1 {
                    for bx in x0..=x1 {
                        buckets.entry((bx, bz)).or_default().push(index as u32);
                    }
                }
            }
        }
        Self {
            bucket_m,
            bucket_margin_m,
            push_cap_m,
            spheres,
            buckets,
            bucketed,
        }
    }

    /// Sorted sphere colliders.
    #[inline]
    #[must_use]
    pub fn spheres(&self) -> &[SphereCollider] {
        &self.spheres
    }

    /// Number of stored spheres.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.spheres.len()
    }

    /// True when no spheres are stored.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spheres.is_empty()
    }

    /// True when `sphere` blocks a character with feet at `feet_y`, step height `step_up_m` and
    /// standing height `height_m`.
    #[inline]
    #[must_use]
    pub fn blocks(sphere: &SphereCollider, feet_y: f32, step_up_m: f32, height_m: f32) -> bool {
        sphere.top() > feet_y + step_up_m && sphere.y - sphere.r < feet_y + height_m
    }

    /// Push `(x, z)` out of every blocking sphere at `feet_y` using `params` (up to 3 passes, total
    /// push capped at [`Self::push_cap_m`]).
    #[must_use]
    pub fn push_out(&self, x: f32, z: f32, feet_y: f32, params: &FootParams) -> [f32; 2] {
        self.push_out_with(
            x,
            z,
            feet_y,
            params.radius_m,
            params.skin_m,
            params.step_up_m,
            params.height_m,
        )
    }

    /// Push `(x, z)` out of every blocking sphere using explicit body dimensions.
    #[expect(
        clippy::too_many_arguments,
        reason = "explicit body dimensions avoid hidden defaults"
    )]
    #[must_use]
    pub fn push_out_with(
        &self,
        x: f32,
        z: f32,
        feet_y: f32,
        radius_m: f32,
        skin_m: f32,
        step_up_m: f32,
        height_m: f32,
    ) -> [f32; 2] {
        if self.spheres.is_empty() {
            return [x, z];
        }
        let (x0, z0) = (x, z);
        let mut x = x;
        let mut z = z;
        let reach = radius_m + skin_m;
        let push_cap = self.push_cap_m;
        let push = |s: &SphereCollider, x: &mut f32, z: &mut f32| {
            if !Self::blocks(s, feet_y, step_up_m, height_m) {
                return false;
            }
            let dx = *x - s.x;
            let dz = *z - s.z;
            let want = s.r + reach;
            let d2 = dx * dx + dz * dz;
            if d2 >= want * want {
                return false;
            }
            let d = math::sqrt(d2);
            let (nx, nz) = if d > 1e-4 { (dx / d, dz / d) } else { (1.0, 0.0) };
            let push = det_min(want - d, push_cap);
            *x += nx * push;
            *z += nz * push;
            true
        };
        for _ in 0..3 {
            let mut moved = false;
            if !self.bucketed || reach > self.bucket_margin_m {
                // A sphere this body touches may be stored in other buckets only.
                for s in &self.spheres {
                    moved |= push(s, &mut x, &mut z);
                }
                if !moved {
                    break;
                }
                continue;
            }
            let (bx, bz) = (
                sphere_bucket_index(x, self.bucket_m),
                sphere_bucket_index(z, self.bucket_m),
            );
            let Some(list) = self.buckets.get(&(bx, bz)) else {
                break;
            };
            for &index in list {
                moved |= push(&self.spheres[index as usize], &mut x, &mut z);
            }
            if !moved {
                break;
            }
        }
        let (mx, mz) = (x - x0, z - z0);
        let moved_m = math::sqrt(mx * mx + mz * mz);
        if moved_m > push_cap {
            let k = push_cap / moved_m;
            return [x0 + mx * k, z0 + mz * k];
        }
        [x, z]
    }
}

impl StateHash for SphereBuckets {
    fn hash_into(&self, mix: &mut Mix) {
        self.bucket_m.hash_into(mix);
        self.bucket_margin_m.hash_into(mix);
        self.push_cap_m.hash_into(mix);
        (self.spheres.len() as u64).hash_into(mix);
        for s in &self.spheres {
            s.hash_into(mix);
        }
    }
}

impl DetState for SphereBuckets {
    const STATE_TAG: [u8; 8] = *b"sphrbkts";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.bucket_m);
        w.f32(self.bucket_margin_m);
        w.f32(self.push_cap_m);
        w.u32(self.spheres.len() as u32);
        for s in &self.spheres {
            s.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let bucket_m = r.f32()?;
        let bucket_margin_m = r.f32()?;
        let push_cap_m = r.f32()?;
        let count = r.u32()? as usize;
        let mut spheres = Vec::with_capacity(count.min(1 << 16));
        for _ in 0..count {
            spheres.push(SphereCollider::load(r)?);
        }
        Ok(Self::with_margin(spheres, bucket_m, bucket_margin_m, push_cap_m))
    }
}

/// One standing building obstacle for [`GridFootStep`]: either a local stamped [`PilotGrid`] or a
/// fallback door-notched wall ring.
#[derive(Clone, Copy, Debug)]
pub struct BuildingCollider<'a> {
    /// Building world origin, metres.
    pub center: [f32; 3],
    /// Building yaw, radians (`+Z` local forward).
    pub yaw: f32,
    /// Optional local-space support grid. When `None` or empty, falls back to the wall ring.
    pub grid: Option<&'a PilotGrid>,
    /// Personnel door center in building-local XZ metres (used when `grid` is absent or empty).
    pub door_local: [f32; 2],
    /// Optional override for wall-ring thickness, metres (`None` uses [`FootParams::building_wall_m`]).
    pub wall_thickness_m: Option<f32>,
    /// Collision layers checked by [`FootParams::filter`].
    pub layers: BodyLayers,
    /// Entity age in ticks checked by [`FootParams::filter`].
    pub age_ticks: u64,
}

/// One oriented rectangular hull obstacle resolved by `push_out_of_hull_box_with_skin`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HullBoxCollider {
    /// Hull world center, metres.
    pub center: [f32; 3],
    /// Hull yaw, radians (`+Z` local forward).
    pub yaw: f32,
    /// Local half-extents `[half_width_x, half_length_z]`, metres.
    pub half_xz: [f32; 2],
    /// Vertical occupancy band `[lo, hi]`, metres, for floor-separation filtering.
    pub band_y: [f32; 2],
    /// Whether this hull stands in a covered passage.
    pub underground: bool,
    /// Collision layers checked by [`FootParams::filter`].
    pub layers: BodyLayers,
    /// Entity age in ticks checked by [`FootParams::filter`].
    pub age_ticks: u64,
}

/// World inputs read by [`GridFootStep`].
#[derive(Clone, Copy)]
pub struct GridFootWorld<'a> {
    /// World-space set-piece support grid.
    pub world_grid: &'a PilotGrid,
    /// Optional multi-level floor query for vertical stick and layer updates.
    pub floor: Option<&'a dyn FloorQuery>,
    /// Ground rule passed to [`Self::floor`].
    pub ground_rule: GroundRule,
    /// Optional pre-sampled base floor height overriding `floor` when `Some`.
    pub base_floor_override: Option<f32>,
    /// Extra support-shape hook (such as [`crate::column_floor::SkylightProps`]).
    pub support_shapes: Option<&'a dyn SupportShapes>,
    /// Standing buildings in entity order.
    pub buildings: &'a [BuildingCollider<'a>],
    /// Oriented hull boxes in entity order.
    pub hull_boxes: &'a [HullBoxCollider],
    /// Loose static boxes (`force_block` boxes never act as walkable floor).
    pub loose_boxes: &'a [Blocker],
    /// Fixed stage boxes (all act as walkable floor candidates).
    pub fixed_boxes: &'a [Blocker],
    /// Optional hull/wreck disc obstacles resolved ahead of `collide_on_foot` when non-empty.
    pub discs: &'a [DiscBody],
    /// Optional spatially bucketed sphere colliders (rocks).
    pub spheres: Option<&'a SphereBuckets>,
    /// True in a vacuum (passed to [`GridFootAirHook`] and [`FootParams::airless_thrust`]).
    pub airless: bool,
}

impl core::fmt::Debug for GridFootWorld<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("GridFootWorld")
            .field("world_cells", &self.world_grid.cells.len())
            .field("has_floor", &self.floor.is_some())
            .field("ground_rule", &self.ground_rule)
            .field("has_support_shapes", &self.support_shapes.is_some())
            .field("buildings", &self.buildings.len())
            .field("hull_boxes", &self.hull_boxes.len())
            .field("loose_boxes", &self.loose_boxes.len())
            .field("fixed_boxes", &self.fixed_boxes.len())
            .field("discs", &self.discs.len())
            .field("has_spheres", &self.spheres.is_some())
            .field("airless", &self.airless)
            .finish()
    }
}

impl<'a> GridFootWorld<'a> {
    /// A world holding only `world_grid` (no buildings, boxes, hull boxes, discs, spheres or
    /// floor query, with air).
    #[inline]
    #[must_use]
    pub const fn grid_only(world_grid: &'a PilotGrid) -> Self {
        Self {
            world_grid,
            floor: None,
            ground_rule: GroundRule::Layered,
            base_floor_override: None,
            support_shapes: None,
            buildings: &[],
            hull_boxes: &[],
            loose_boxes: &[],
            fixed_boxes: &[],
            discs: &[],
            spheres: None,
            airless: false,
        }
    }
}

/// Persistent state of a character stepped by [`GridFootStep`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridFootState {
    /// Feet position in world metres (`[x, y, z]`).
    pub position: [f32; 3],
    /// Velocity in m/s (`[vx, vy, vz]`).
    pub velocity: [f32; 3],
    /// True while airborne (disables floor stick and enables airborne clearance over hull boxes).
    pub airborne: bool,
    /// True when standing in a covered passage (used by the floor-band separation rule).
    pub underground: bool,
    /// Multi-level floor layer index (`0` outdoors, `1..` under cover).
    pub layer: u32,
    /// Collision layers checked by [`FootParams::filter`].
    pub layers: BodyLayers,
    /// Entity age in ticks checked by [`FootParams::filter`].
    pub age_ticks: u64,
}

impl GridFootState {
    /// A grounded character at `position` at rest, on all layers with maximum age.
    #[inline]
    #[must_use]
    pub const fn at(position: [f32; 3]) -> Self {
        Self {
            position,
            velocity: [0.0; 3],
            airborne: false,
            underground: false,
            layer: 0,
            layers: BodyLayers::ALL,
            age_ticks: u64::MAX,
        }
    }
}

impl StateHash for GridFootState {
    fn hash_into(&self, mix: &mut Mix) {
        self.position.hash_into(mix);
        self.velocity.hash_into(mix);
        self.airborne.hash_into(mix);
        self.underground.hash_into(mix);
        self.layer.hash_into(mix);
        self.layers.member.hash_into(mix);
        self.layers.collides.hash_into(mix);
        self.age_ticks.hash_into(mix);
    }
}

impl DetState for GridFootState {
    const STATE_TAG: [u8; 8] = *b"gfootst\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for v in self.position.into_iter().chain(self.velocity) {
            w.f32(v);
        }
        w.bool(self.airborne);
        w.bool(self.underground);
        w.u32(self.layer);
        w.u32(self.layers.member);
        w.u32(self.layers.collides);
        w.u64(self.age_ticks);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position: [r.f32()?, r.f32()?, r.f32()?],
            velocity: [r.f32()?, r.f32()?, r.f32()?],
            airborne: r.bool()?,
            underground: r.bool()?,
            layer: r.u32()?,
            layers: BodyLayers {
                member: r.u32()?,
                collides: r.u32()?,
            },
            age_ticks: r.u64()?,
        })
    }
}

/// One tick's input to [`GridFootStep`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GridFootInput {
    /// Horizontal displacement to sweep across the support grid and boxes (`[dx, dz]`, metres).
    /// Zero runs the in-place `collide_on_foot` pass.
    pub delta_xz: [f32; 2],
    /// When `true` and `!state.airborne`, stick vertically to reachable floors and steps.
    pub stick_floor: bool,
    /// Whether jetpack or air thrust is held this tick (forwarded to [`GridFootAirHook`]).
    pub thrust: bool,
}

/// Values passed to a game's [`GridFootAirHook`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridFootAirArgs {
    /// Feet position at the start of the tick, metres.
    pub position: [f32; 3],
    /// Velocity at the start of the tick, m/s.
    pub velocity: [f32; 3],
    /// Whether the character is airborne.
    pub airborne: bool,
    /// Whether thrust is held this tick.
    pub thrust: bool,
    /// Whether the world is a vacuum.
    pub airless: bool,
    /// The configured vacuum thrust rule.
    pub airless_thrust: AirlessThrust,
    /// Fixed tick length, seconds.
    pub dt: f32,
}

/// Result returned by a game's [`GridFootAirHook`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GridFootAirAction {
    /// Updated velocity, m/s.
    pub velocity: [f32; 3],
    /// True if thrust fired this tick.
    pub thrusting: bool,
    /// True if thrust was refused in vacuum.
    pub thrust_refused: bool,
}

/// Game-owned air-control and jetpack hook for [`GridFootStep`]. Must be a pure function of its
/// arguments.
#[derive(Clone, Copy)]
pub struct GridFootAirHook(pub fn(&GridFootAirArgs) -> GridFootAirAction);

impl core::fmt::Debug for GridFootAirHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("GridFootAirHook(..)")
    }
}

impl PartialEq for GridFootAirHook {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::fn_addr_eq(self.0, other.0)
    }
}

/// Outcome of one [`GridFootStep`] tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GridFootReport {
    /// True when `dt` was non-finite or non-positive and nothing ran.
    pub skipped: bool,
    /// True when horizontal collision moved the character by more than `1e-3` m (Manhattan XZ).
    pub pushed: bool,
    /// Resolved vertical floor elevation when vertical stick ran.
    pub floor_y: Option<f32>,
    /// True when the air/jetpack hook thrust this tick.
    pub thrusting: bool,
    /// True when thrust was held in a vacuum under [`AirlessThrust::Refuse`].
    pub thrust_refused: bool,
}

/// True when two bodies stand on different vertical floors: either is underground and their
/// vertical bands do not overlap.
#[inline]
#[must_use]
pub fn bodies_on_different_floors(
    a_underground: bool,
    a_band: [f32; 2],
    b_underground: bool,
    b_band: [f32; 2],
) -> bool {
    (a_underground || b_underground) && (a_band[1] < b_band[0] || b_band[1] < a_band[0])
}

/// The stamped-grid on-foot character controller implementing [`CharacterStep`].
///
/// Holds reusable scratch buffers only: two steppers with different call histories produce
/// identical bits on the same inputs.
#[derive(Clone, Debug, Default)]
pub struct GridFootStep {
    air_hook: Option<GridFootAirHook>,
    boxes_scratch: Vec<Blocker>,
    cells_scratch: Vec<(i32, i32)>,
    discs_scratch: Vec<DiscBody>,
    records_scratch: Vec<ContactRecord>,
}

impl GridFootStep {
    /// Construct a stepper with empty scratch buffers and no air hook.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Install a game-owned air-control / jetpack hook.
    #[must_use]
    pub fn with_air_hook(mut self, hook: GridFootAirHook) -> Self {
        self.air_hook = Some(hook);
        self
    }

    /// Parameterized [`crate::compat::onfoot::slide_move`] driven by [`FootParams`].
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the compat slide_move signature with FootParams"
    )]
    #[must_use]
    pub fn slide_move(
        params: &FootParams,
        grid: &PilotGrid,
        boxes: &[Blocker],
        from_x: f32,
        from_z: f32,
        to_x: f32,
        to_z: f32,
        feet_y: f32,
    ) -> [f32; 2] {
        slide_move_with(
            params.height_m,
            params.cell_m,
            params.skin_m,
            params.step_up_m,
            grid,
            boxes,
            from_x,
            from_z,
            to_x,
            to_z,
            feet_y,
            params.radius_m,
        )
    }

    /// Parameterized [`crate::compat::onfoot::resolve_feet`] driven by [`FootParams`].
    #[must_use]
    pub fn resolve_feet(
        params: &FootParams,
        feet: [f32; 3],
        delta_xz: [f32; 2],
        floor: impl Fn(f32, f32) -> f32,
        grid: &PilotGrid,
        boxes: &[Blocker],
        stick: bool,
    ) -> [f32; 3] {
        resolve_feet_with(
            params.height_m,
            params.cell_m,
            params.skin_m,
            params.step_up_m,
            params.step_down_m,
            params.radius_m,
            feet,
            delta_xz,
            floor,
            grid,
            boxes,
            stick,
        )
    }

    /// On-foot support elevation at `(x, z)` from `base`: checks the world support grid, the
    /// [`SupportShapes`] hook, building grids, loose boxes (skipping `force_block`) and fixed
    /// boxes in exact order.
    #[must_use]
    pub fn floor_y(
        params: &FootParams,
        world: &GridFootWorld<'_>,
        x: f32,
        z: f32,
        feet_y: f32,
        base: f32,
    ) -> f32 {
        let radius = params.radius_m;
        let mut support = base;
        if let Some(top) =
            world
                .world_grid
                .support_with(params.cell_m, params.step_up_m, x, z, feet_y, radius)
        {
            accept_support_with(&mut support, top, feet_y, params.step_up_m, params.step_down_m);
        }
        if let Some(shapes) = world.support_shapes
            && let Some((_, top)) = shapes.top_at(x, z)
            && top <= feet_y + params.step_up_m + 0.02
            && top > support
        {
            support = top;
        }
        for b in world.buildings {
            let Some(grid) = b.grid else {
                continue;
            };
            let local = world_to_local(x, z, b.center, b.yaw);
            if let Some(top) = grid.support_with(
                params.cell_m,
                params.step_up_m,
                local[0],
                local[1],
                feet_y - b.center[1],
                radius,
            ) {
                accept_support_with(
                    &mut support,
                    top + b.center[1],
                    feet_y,
                    params.step_up_m,
                    params.step_down_m,
                );
            }
        }
        for box_ in world.loose_boxes {
            if box_.force_block {
                continue;
            }
            if x < box_.min[0] - radius
                || x > box_.max[0] + radius
                || z < box_.min[2] - radius
                || z > box_.max[2] + radius
            {
                continue;
            }
            accept_support_with(
                &mut support,
                box_.max[1],
                feet_y,
                params.step_up_m,
                params.step_down_m,
            );
        }
        for box_ in world.fixed_boxes {
            if x < box_.min[0] - radius
                || x > box_.max[0] + radius
                || z < box_.min[2] - radius
                || z > box_.max[2] + radius
            {
                continue;
            }
            accept_support_with(
                &mut support,
                box_.max[1],
                feet_y,
                params.step_up_m,
                params.step_down_m,
            );
        }
        support
    }

    fn resolve_obstacle_discs(&mut self, params: &FootParams, discs: &[DiscBody], state: &mut GridFootState) {
        self.discs_scratch.clear();
        self.records_scratch.clear();
        let foot_layer = if state.underground && state.layer == 0 {
            1
        } else {
            state.layer
        };
        let mut foot = DiscBody::new(
            EntityId {
                index: 0,
                generation: 0,
            },
            state.position,
            state.velocity,
            params.radius_m,
        )
        .with_role(DiscRole::Foot);
        foot.airborne = state.airborne;
        foot.layer = foot_layer;
        foot.layers = state.layers;
        foot.age_ticks = state.age_ticks;
        self.discs_scratch.push(foot);

        for (i, d) in discs.iter().enumerate() {
            let mut obs = *d;
            obs.id = EntityId {
                index: (i as u32) + 1,
                generation: 0,
            };
            if obs.role == DiscRole::Hull {
                // Immutable obstacle in `&GridFootWorld`: push the foot character 100% clear.
                obs.parked = true;
            }
            self.discs_scratch.push(obs);
        }

        let mut disc_params = DiscPushParams::compat_fixture();
        disc_params.filter = params.filter;
        disc_params.airborne_clear_fixed_m = params.airborne_clear_static_m;
        disc_params.floor = DiscFloorRule::Bands {
            below_m: params.body_band_below_m,
            above_m: params.body_band_above_m,
            tall_above_m: params.building_band_above_m,
        };
        let solver = DiscPushSolver::new(PinnedLibm);
        let _ = solver.step(
            &disc_params,
            &mut self.discs_scratch,
            &mut |_, _| true,
            &mut self.records_scratch,
        );
        state.position = self.discs_scratch[0].pos;
        state.velocity = self.discs_scratch[0].vel;
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "explicit step inputs avoid intermediate borrowing wrappers"
    )]
    fn push_buildings_and_hull_boxes(
        &mut self,
        params: &FootParams,
        world: &GridFootWorld<'_>,
        state: &GridFootState,
        feet_y: f32,
        foot_band: [f32; 2],
        x: &mut f32,
        z: &mut f32,
    ) {
        let foot_under = state.underground;
        let radius = params.radius_m;
        for b in world.buildings {
            if !params
                .filter
                .passes(state.layers, b.layers, state.age_ticks, b.age_ticks)
            {
                continue;
            }
            let building_band = [
                b.center[1] - params.body_band_below_m,
                b.center[1] + params.building_band_above_m,
            ];
            if bodies_on_different_floors(foot_under, foot_band, false, building_band) {
                continue;
            }
            if let Some(grid) = b.grid.filter(|g| !g.cells.is_empty()) {
                let local = world_to_local(*x, *z, b.center, b.yaw);
                let slid = grid.slide_with_scratch(
                    params.height_m,
                    params.cell_m,
                    params.skin_m,
                    params.step_up_m,
                    local[0],
                    local[1],
                    feet_y - b.center[1],
                    radius,
                    &mut self.cells_scratch,
                );
                let world_xz = local_to_world(slid[0], slid[1], b.center, b.yaw);
                *x = world_xz[0];
                *z = world_xz[1];
            } else {
                let next = push_out_of_wall_ring_with(
                    params.door_width_m,
                    params.skin_m,
                    [*x, *z],
                    [b.center[0], b.center[2]],
                    b.yaw,
                    b.door_local,
                    b.wall_thickness_m.unwrap_or(params.building_wall_m),
                    radius,
                );
                *x = next[0];
                *z = next[1];
            }
        }
        for h in world.hull_boxes {
            if !params
                .filter
                .passes(state.layers, h.layers, state.age_ticks, h.age_ticks)
            {
                continue;
            }
            if bodies_on_different_floors(foot_under, foot_band, h.underground, h.band_y) {
                continue;
            }
            if state.airborne && (feet_y - h.center[1]).abs() > params.airborne_clear_static_m {
                continue;
            }
            let next =
                push_out_of_hull_box_with_skin([*x, *z], h.center, h.yaw, h.half_xz, radius, params.skin_m);
            *x = next[0];
            *z = next[1];
        }
    }
}

impl CharacterStep<GridFootWorld<'_>> for GridFootStep {
    type Params = FootParams;
    type State = GridFootState;
    type Input = GridFootInput;
    type Report = GridFootReport;

    fn step(
        &mut self,
        params: &Self::Params,
        world: &GridFootWorld<'_>,
        state: &mut Self::State,
        input: &Self::Input,
        dt: f32,
    ) -> Self::Report {
        let _span = tracing::trace_span!("grid_foot.step").entered();
        if !dt.is_finite() || dt <= 0.0 {
            return GridFootReport {
                skipped: true,
                ..Default::default()
            };
        }

        let mut report = GridFootReport::default();

        // 1. Game-owned air control / jetpack hook.
        if let Some(hook) = self.air_hook {
            let action = (hook.0)(&GridFootAirArgs {
                position: state.position,
                velocity: state.velocity,
                airborne: state.airborne,
                thrust: input.thrust,
                airless: world.airless,
                airless_thrust: params.airless_thrust,
                dt,
            });
            state.velocity = action.velocity;
            report.thrusting = action.thrusting;
            report.thrust_refused = action.thrust_refused;
        } else if input.thrust && world.airless && params.airless_thrust == AirlessThrust::Refuse {
            report.thrust_refused = true;
        }

        // 2. Optional obstacle discs (hulls and wrecks).
        if !world.discs.is_empty() {
            self.resolve_obstacle_discs(params, world.discs, state);
        }

        // Gather loose and fixed boxes into scratch without allocating once warm.
        self.boxes_scratch.clear();
        self.boxes_scratch.extend_from_slice(world.loose_boxes);
        self.boxes_scratch.extend_from_slice(world.fixed_boxes);

        let feet_y = state.position[1];
        let foot_band = [
            feet_y - params.body_band_below_m,
            feet_y + params.body_band_above_m,
        ];
        let has_delta = input.delta_xz[0] != 0.0 || input.delta_xz[1] != 0.0;

        let (old_x, old_z, mut x, mut z) = if !has_delta {
            // Exact in-place `collide_on_foot` resolution order:
            // buildings -> hull boxes -> world grid + boxes -> rock spheres -> velocity projection.
            let old_x = state.position[0];
            let old_z = state.position[2];
            let mut x = old_x;
            let mut z = old_z;
            self.push_buildings_and_hull_boxes(params, world, state, feet_y, foot_band, &mut x, &mut z);
            let slid = slide_move_with_scratch(
                params.height_m,
                params.cell_m,
                params.skin_m,
                params.step_up_m,
                world.world_grid,
                &self.boxes_scratch,
                x,
                z,
                x,
                z,
                feet_y,
                params.radius_m,
                &mut self.cells_scratch,
            );
            x = slid[0];
            z = slid[1];
            (old_x, old_z, x, z)
        } else {
            // Swept horizontal step across the world grid and static boxes, followed by buildings,
            // hull boxes and (if moved) a settle pass on the world grid.
            let swept = slide_move_with_scratch(
                params.height_m,
                params.cell_m,
                params.skin_m,
                params.step_up_m,
                world.world_grid,
                &self.boxes_scratch,
                state.position[0],
                state.position[2],
                state.position[0] + input.delta_xz[0],
                state.position[2] + input.delta_xz[1],
                feet_y,
                params.radius_m,
                &mut self.cells_scratch,
            );
            let old_x = swept[0];
            let old_z = swept[1];
            let mut x = old_x;
            let mut z = old_z;
            if !world.buildings.is_empty() || !world.hull_boxes.is_empty() {
                self.push_buildings_and_hull_boxes(params, world, state, feet_y, foot_band, &mut x, &mut z);
                if x != old_x || z != old_z {
                    let settled = slide_move_with_scratch(
                        params.height_m,
                        params.cell_m,
                        params.skin_m,
                        params.step_up_m,
                        world.world_grid,
                        &self.boxes_scratch,
                        x,
                        z,
                        x,
                        z,
                        feet_y,
                        params.radius_m,
                        &mut self.cells_scratch,
                    );
                    x = settled[0];
                    z = settled[1];
                }
            }
            (old_x, old_z, x, z)
        };

        // 4. Rock-sphere buckets.
        if let Some(spheres) = world.spheres {
            let pushed = spheres.push_out(x, z, feet_y, params);
            x = pushed[0];
            z = pushed[1];
        }

        // 5. Commit XZ and cancel velocity into the push normal.
        let moved = (x - old_x).abs() + (z - old_z).abs() > 1e-3;
        state.position[0] = x;
        state.position[2] = z;
        if moved {
            report.pushed = true;
            let cx = x - old_x;
            let cz = z - old_z;
            let c2 = cx * cx + cz * cz;
            if c2 > 1e-8 {
                let inv = 1.0 / math::sqrt(c2);
                let nx = cx * inv;
                let nz = cz * inv;
                let v = &mut state.velocity;
                let into = -(v[0] * nx + v[2] * nz);
                if into > 0.0 {
                    v[0] += nx * into;
                    v[2] += nz * into;
                }
            }
        }

        // 6. Optional vertical floor stick.
        if input.stick_floor && !state.airborne {
            let ground = world.base_floor_override.unwrap_or_else(|| {
                world
                    .floor
                    .and_then(|fq| fq.floor_with_rule([x, z], feet_y, world.ground_rule))
                    .map_or(feet_y, |s| s.y)
            });
            let y = resolve_feet_vertical_with(
                params.cell_m,
                params.step_up_m,
                params.step_down_m,
                params.radius_m,
                x,
                z,
                feet_y,
                ground,
                world.world_grid,
                &self.boxes_scratch,
            );
            state.position[1] = y;
            report.floor_y = Some(y);
            if let Some(fq) = world.floor {
                state.layer = fq.layer_of_point(state.position);
            }
        }

        report
    }
}

/// Compat passage-floor constraint for [`regia_phys_core::query::free_spot`]: keeps dismount or
/// placement candidates inside the passage floor when the anchor stands on a passage floor.
#[derive(Clone, Copy, Debug)]
pub struct CompatGalleryFloor<'a, N = ()> {
    terrain: Option<&'a TerrainSampler>,
    tunnels: &'a TunnelsState<N>,
    params: FloorBandParams,
}

impl<'a, N> CompatGalleryFloor<'a, N> {
    /// Construct a gallery floor constraint over `terrain`, `tunnels` and `params`.
    #[inline]
    #[must_use]
    pub const fn new(
        terrain: Option<&'a TerrainSampler>,
        tunnels: &'a TunnelsState<N>,
        params: FloorBandParams,
    ) -> Self {
        Self {
            terrain,
            tunnels,
            params,
        }
    }
}

impl<N> FreeSpotFloor for CompatGalleryFloor<'_, N> {
    fn anchor_floor(&self, center: [f32; 3]) -> Option<f32> {
        let floor = self
            .tunnels
            .move_floor(self.terrain, center[0], center[2], center[1]);
        (floor.surface == FloorSurface::TunnelFloor
            && center[1] - floor.point[1] < self.params.max_anchor_drop_m)
            .then_some(floor.point[1])
    }

    fn same_floor(&self, anchor: f32, at: [f32; 3], radius: f32) -> bool {
        let Some(mesh) = self.tunnels.mesh.as_ref().filter(|_| self.tunnels.enabled) else {
            return true;
        };
        let pad = radius + self.params.pad_extra_m;
        [[0.0, 0.0], [pad, 0.0], [-pad, 0.0], [0.0, pad], [0.0, -pad]]
            .iter()
            .all(|[dx, dz]| {
                mesh.floors_at(at[0] + dx, at[2] + dz)
                    .iter()
                    .any(|f| (f.point[1] - anchor).abs() < self.params.band_m)
            })
    }
}
