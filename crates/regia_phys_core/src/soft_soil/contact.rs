// SPDX-License-Identifier: BSD-3-Clause
// Portions ported from Project Chrono (https://github.com/projectchrono/chrono, commit
// bfb9e63c403b021bb2acc23bc8c80eba4cdc3b56), src/chrono_vehicle/terrain/SCMTerrain.h and
// src/chrono_vehicle/terrain/SCMTerrain.cpp, BSD-3-Clause license.
// Copyright (c) 2016, Project Chrono Development Team
// All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification, are permitted
// provided that the following conditions are met:
//
//  - Redistributions of source code must retain the above copyright notice, this list of conditions
//    and the following disclaimer.
//  - Redistributions in binary form must reproduce the above copyright notice, this list of
//    conditions and the following disclaimer in the documentation and/or other materials provided
//    with the distribution.
//  - Neither the name of the copyright holder nor the names of its contributors may be used to
//    endorse or promote products derived from this software without specific prior written
//    permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND ANY EXPRESS OR
// IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
// FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR
// CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
// DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER
// IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT
// OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//
// ADR-16973. Mark: adapt. Ported: the node loop of SCMLoader::ComputeInternalForces: sinkage from the
// hit level, the elastic trial pressure, the switch to the Bekker-Wong curve past the yield pressure
// with the plastic sinkage it leaves, the damping term on the normal speed, slip accumulated per node,
// the Janosi-Hanamoto shear under the Mohr-Coulomb strength, and contact patches by flood fill with
// the patch term from the perimeter and area of the patch's convex hull. Changed: the hit level comes
// from the analytic shape of each footprint instead of a ray cast; the curve is taken only where it
// lies below the elastic line; slip is a vector that is cleared on release and capped; the hull is
// widened by half a cell on every side; the pressure acts along the footprint's own surface normal
// (through the axle of a wheel) instead of the ground normal, so it turns no wheel and a wheel at rest
// in its rut stays there; forces are summed per footprint and returned to the caller.

//! Footprints and the contact step of the soft-soil grid.

use core::cmp::Ordering;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Mutex, PoisonError};

use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min, total_cmp};
use crate::linalg::{Vec3, sqrt};
use crate::solver::tasks::{MAX_WORKERS, TaskExecutor};

use super::grid::{Cursor, MAX_INDEX, SoilGrid, SoilSurface, TILE_SHIFT, cell_key, local_of, tile_of};
use super::{SoilError, SoilParams};

/// The most corners a convex plate footprint may have.
pub const MAX_FOOTPRINT_VERTS: usize = 8;

/// The largest cell span of one footprint along X or Z.
const MAX_SPAN: f32 = 1024.0;
/// The most cells one footprint's bounding rectangle may hold.
const MAX_BOX_CELLS: f32 = 65536.0;
/// Footprints per task of the parallel candidate pass.
const CHUNK: usize = 4;
/// Slip is capped at this many shear moduli: the shear law is saturated to 0.25 % there.
const SLIP_CAP: f32 = 6.0;
/// The smallest Y of a plate's unit normal.
const MIN_PLATE_UP: f32 = 0.05;
/// A direction with a Y component below this is treated as horizontal.
const FLAT: f32 = 1.0e-6;
/// The smallest cosine between a footprint's surface normal and the ground normal that the pressure
/// direction is scaled by: a steeper surface pushes sideways with at most five times its pressure.
const MIN_FACING: f32 = 0.2;
/// A contact point further from the axle than this share of the radius lies on the wheel's tread.
const TREAD: f32 = 0.999;

/// The shape of a [`Footprint`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FootprintShape {
    /// A wheel: a cylinder around the footprint's position.
    Wheel {
        /// The axle direction (any length).
        axle: Vec3,
        /// Radius in meters.
        radius: f32,
        /// Half the width along the axle, in meters.
        half_width: f32,
    },
    /// One pad or one run of a track: a box around the footprint's position.
    TrackPad {
        /// The direction the vehicle drives in (any length).
        forward: Vec3,
        /// The pad's up direction (any length; the part along `forward` is ignored).
        up: Vec3,
        /// Half the length along `forward`, in meters.
        half_length: f32,
        /// Half the width across, in meters.
        half_width: f32,
        /// Half the thickness along `up`, in meters.
        half_height: f32,
        /// Speed of the belt relative to the hull in meters per second: the pad's surface moves at
        /// the footprint's velocity minus `belt_speed` along `forward`. Zero for a pad given its own
        /// velocity.
        belt_speed: f32,
    },
    /// A flat convex plate through the footprint's position.
    Convex {
        /// The plate's first in-plane direction (any length; the part along `up` is ignored).
        forward: Vec3,
        /// The plate's normal (any length). It must point upward: a plate tilted more than about
        /// 87 degrees is refused.
        up: Vec3,
        /// Corners in plate coordinates `[along forward, along forward x up]`, meters,
        /// counter-clockwise. Only the first `count` are used.
        verts: [[f32; 2]; MAX_FOOTPRINT_VERTS],
        /// Corners used, `3..=MAX_FOOTPRINT_VERTS`.
        count: u8,
    },
}

/// One body surface pressed on the soil in a step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Footprint {
    /// The caller's name for the footprint. It orders footprints inside the step, so the step does
    /// not depend on the order of the list: give every footprint its own id.
    pub id: u64,
    /// The shape.
    pub shape: FootprintShape,
    /// World position of the shape's center, meters.
    pub position: Vec3,
    /// Velocity of the center, meters per second.
    pub linear_velocity: Vec3,
    /// Angular velocity in radians per second, world axes. For a wheel this includes its spin.
    pub angular_velocity: Vec3,
}

impl Footprint {
    /// A wheel at rest: a cylinder of `radius` and `half_width` around `center` with its axle along
    /// `axle`.
    pub const fn wheel(id: u64, center: Vec3, axle: Vec3, radius: f32, half_width: f32) -> Self {
        Self {
            id,
            shape: FootprintShape::Wheel {
                axle,
                radius,
                half_width,
            },
            position: center,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
        }
    }

    /// A track pad at rest with a still belt: a box around `center`.
    pub const fn track_pad(
        id: u64,
        center: Vec3,
        forward: Vec3,
        up: Vec3,
        half_length: f32,
        half_width: f32,
        half_height: f32,
    ) -> Self {
        Self {
            id,
            shape: FootprintShape::TrackPad {
                forward,
                up,
                half_length,
                half_width,
                half_height,
                belt_speed: 0.0,
            },
            position: center,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
        }
    }

    /// A flat convex plate at rest through `center` with normal `up`. `verts` are its corners in
    /// plate coordinates `[along forward, along forward x up]` in meters, in either winding.
    ///
    /// # Errors
    /// [`SoilError::BadFootprint`] for fewer than 3 or more than [`MAX_FOOTPRINT_VERTS`] corners, a
    /// corner that is not finite, or an outline that is not convex or has no area.
    pub fn plate(
        id: u64,
        center: Vec3,
        forward: Vec3,
        up: Vec3,
        verts: &[[f32; 2]],
    ) -> Result<Self, SoilError> {
        let count = verts.len();
        if !(3..=MAX_FOOTPRINT_VERTS).contains(&count) {
            return Err(SoilError::BadFootprint);
        }
        if verts.iter().any(|v| !(v[0].is_finite() && v[1].is_finite())) {
            return Err(SoilError::BadFootprint);
        }
        let mut doubled_area = 0.0_f32;
        for (n, a) in verts.iter().enumerate() {
            let b = verts[(n + 1) % count];
            doubled_area += a[0] * b[1] - b[0] * a[1];
        }
        let mut stored = [[0.0_f32; 2]; MAX_FOOTPRINT_VERTS];
        for (n, slot) in stored.iter_mut().take(count).enumerate() {
            *slot = if doubled_area < 0.0 {
                verts[count - 1 - n]
            } else {
                verts[n]
            };
        }
        let mut turns = 0.0_f32;
        for n in 0..count {
            let (a, b, c) = (stored[n], stored[(n + 1) % count], stored[(n + 2) % count]);
            let turn = (b[0] - a[0]) * (c[1] - b[1]) - (b[1] - a[1]) * (c[0] - b[0]);
            let convex = turn >= 0.0;
            if !convex {
                return Err(SoilError::BadFootprint);
            }
            turns += turn;
        }
        let has_area = doubled_area.is_finite() && doubled_area != 0.0 && turns > 0.0;
        if !has_area {
            return Err(SoilError::BadFootprint);
        }
        Ok(Self {
            id,
            shape: FootprintShape::Convex {
                forward,
                up,
                verts: stored,
                count: count as u8,
            },
            position: center,
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
        })
    }

    /// The same footprint moving with `linear` velocity of its center and `angular` velocity.
    #[must_use]
    pub const fn with_velocity(mut self, linear: Vec3, angular: Vec3) -> Self {
        self.linear_velocity = linear;
        self.angular_velocity = angular;
        self
    }

    /// The same track pad with its belt running at `belt_speed` meters per second. Other shapes are
    /// returned unchanged.
    #[must_use]
    pub const fn with_belt_speed(mut self, speed: f32) -> Self {
        if let FootprintShape::TrackPad {
            forward,
            up,
            half_length,
            half_width,
            half_height,
            ..
        } = self.shape
        {
            self.shape = FootprintShape::TrackPad {
                forward,
                up,
                half_length,
                half_width,
                half_height,
                belt_speed: speed,
            };
        }
        self
    }

    /// Every field as bits, in a fixed order: the tie-break between footprints with one id.
    fn bits(&self) -> [u32; 33] {
        let mut out = [0_u32; 33];
        let mut at = 0;
        let mut put = |value: f32| {
            out[at] = value.to_bits();
            at += 1;
        };
        for v in [self.position, self.linear_velocity, self.angular_velocity] {
            put(v.x);
            put(v.y);
            put(v.z);
        }
        match self.shape {
            FootprintShape::Wheel {
                axle,
                radius,
                half_width,
            } => {
                put(0.0);
                for value in [axle.x, axle.y, axle.z, radius, half_width] {
                    put(value);
                }
            }
            FootprintShape::TrackPad {
                forward,
                up,
                half_length,
                half_width,
                half_height,
                belt_speed,
            } => {
                put(1.0);
                for value in [forward.x, forward.y, forward.z, up.x, up.y, up.z] {
                    put(value);
                }
                for value in [half_length, half_width, half_height, belt_speed] {
                    put(value);
                }
            }
            FootprintShape::Convex {
                forward,
                up,
                verts,
                count,
            } => {
                put(2.0);
                for value in [forward.x, forward.y, forward.z, up.x, up.y, up.z] {
                    put(value);
                }
                put(f32::from(count));
                for corner in verts.iter().take(usize::from(count)) {
                    put(corner[0]);
                    put(corner[1]);
                }
            }
        }
        out
    }
}

/// What the soil does to one footprint in a step. All zero when the footprint touches nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FootprintResult {
    /// Force of the soil on the footprint, newtons, world axes.
    pub force: Vec3,
    /// Torque of the soil on the footprint about its position, newton meters, world axes.
    pub torque: Vec3,
    /// Ground area in contact, square meters.
    pub contact_area: f32,
    /// Area-weighted mean sinkage along the ground normal, meters.
    pub mean_sinkage: f32,
    /// The largest sinkage of a contact cell, meters.
    pub max_sinkage: f32,
    /// Force opposing travel from the work of pressing the rut in this step, newtons: that work over
    /// the horizontal distance the footprint moved. Zero for a footprint that does not travel. It is
    /// a readout: the horizontal part of `force` already carries it.
    pub motion_resistance: f32,
    /// Longitudinal slip, `-1..=1`: positive when a wheel's rim or a track's belt runs faster than the
    /// footprint travels (drive slip), negative when slower (skid). Zero for a plate.
    pub slip_ratio: f32,
    /// Area-weighted mean sliding speed of the surface on the soil, meters per second.
    pub slip_speed: f32,
    /// How fast the normal force grows as the footprint moves further into the soil, newtons per
    /// meter: each cell counts with the slope of the branch it is on, the first-loading curve or the
    /// elastic line. Integrate the body with a step that is implicit in it.
    pub normal_stiffness: f32,
    /// How fast the normal force falls as the footprint moves out of the soil, newtons per meter:
    /// every cell unloads along its elastic line, so this is far larger than `normal_stiffness`
    /// while the soil yields. A step that is implicit in the stiffness uses this value when the
    /// footprint ends the step moving away from the ground, and `normal_stiffness` otherwise.
    pub unloading_stiffness: f32,
    /// How fast the normal force grows with closing speed, newton seconds per meter.
    pub normal_damping: f32,
    /// Cells in contact.
    pub cells: u32,
}

/// Counts of one step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SoilStepReport {
    /// Cells in contact with a footprint.
    pub contact_cells: u32,
    /// Separate contact patches.
    pub patches: u32,
    /// Tiles built from the surface sampler.
    pub tiles_created: u32,
    /// Tiles dropped to stay inside the tile budget.
    pub tiles_evicted: u32,
    /// Cells under a footprint that had no tile because the budget was full of tiles in use.
    pub cells_dropped: u32,
    /// Footprints skipped: a value that is not finite, a direction of zero length, a size of zero or
    /// less, a plate tilted past its limit, or a shape spanning more than 1,024 cells along an axis or
    /// 65,536 cells in its bounding rectangle. A skipped footprint gets a zero result.
    pub footprints_rejected: u32,
}

/// A footprint made ready for the step: checked, axes made unit, cell range found.
#[derive(Clone, Copy)]
pub(super) struct Prepared {
    /// Index into the caller's list.
    source: u32,
    /// Whether the footprint takes part.
    valid: bool,
    /// Cell range, inclusive. Empty when `max < min`.
    min_ix: i32,
    max_ix: i32,
    min_iz: i32,
    max_iz: i32,
    /// Wheel: unit axle. Pad: unit forward. Plate: unit forward in the plate.
    a: Vec3,
    /// Pad: unit up. Plate: unit normal.
    b: Vec3,
    /// Pad and plate: unit side.
    c: Vec3,
}

/// A cell under a footprint with the height the footprint's surface has over it.
#[derive(Clone, Copy)]
pub(super) struct Cand {
    pub(super) key: u64,
    pub(super) ceil: f32,
    rank: u32,
    ix: i32,
    iz: i32,
}

/// A cell a footprint presses on.
#[derive(Clone, Copy)]
pub(super) struct Contact {
    pub(super) key: u64,
    pub(super) ix: i32,
    pub(super) iz: i32,
    /// Slot of the cell's tile.
    pub(super) slot: u32,
    /// The footprint, by its place in id order.
    rank: u32,
    /// Index of the contact patch.
    pub(super) patch: u32,
    ceil: f32,
    /// Sinkage along the normal.
    sinkage: f32,
    /// Pressure on the elastic line.
    trial: f32,
    /// Plastic sinkage added in this step.
    pub(super) dplastic: f32,
}

/// One connected group of contact cells of one footprint.
#[derive(Clone, Copy)]
pub(super) struct Patch {
    /// Perimeter over twice the area, per meter: the reciprocal of the patch length in the pressure
    /// law.
    oob: f32,
    /// Soil pressed down in this step, as the sum of the cells' height loss.
    pub(super) moved: f32,
    /// Cells around the patch that take the soil.
    pub(super) boundary: u32,
}

/// A contact cell tagged with its patch, for the hull pass.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PatchPoint {
    patch: u32,
    ix: i32,
    iz: i32,
}

/// Sums over the contact cells of one footprint.
#[derive(Clone, Copy, Default)]
struct Accum {
    force: Vec3,
    torque: Vec3,
    area: f32,
    sinkage_area: f32,
    max_sinkage: f32,
    work: f32,
    slip_area: f32,
    stiffness: f32,
    unloading: f32,
    damping: f32,
    cells: u32,
}

/// Work lists of a step. They keep their storage between steps, so a step over known ground
/// allocates nothing.
#[derive(Default)]
pub(super) struct Scratch {
    order: Vec<u32>,
    prepared: Vec<Prepared>,
    tiles_needed: Vec<u64>,
    /// Cells under any footprint, one entry per cell, in key order.
    pub(super) cands: Vec<Cand>,
    /// Cells in contact, in key order.
    pub(super) contacts: Vec<Contact>,
    parent: Vec<u32>,
    pub(super) patches: Vec<Patch>,
    points: Vec<PatchPoint>,
    hull: Vec<[i32; 2]>,
    accum: Vec<Accum>,
    chunks: Vec<Mutex<Vec<Cand>>>,
    /// Cells a footprint left in this step.
    pub(super) released: Vec<u64>,
    /// Cells around patches, as `(patch, key)`.
    pub(super) boundary: Vec<(u32, u64)>,
    /// Cells that start sliding in this step.
    pub(super) seeds: Vec<u64>,
    /// The next round's sliding cells.
    pub(super) next: Vec<u64>,
}

/// Make room for `need` entries. The list grows to twice the need, so a need that wobbles from step
/// to step does not grow it again.
pub(super) fn ensure<T>(list: &mut Vec<T>, need: usize) {
    if list.capacity() < need {
        let want = 2 * need.max(128);
        list.reserve(want.saturating_sub(list.len()));
    }
}

/// The ceiling of the footprint over the cell `key`, if a footprint covers it.
pub(super) fn cover(cands: &[Cand], key: u64) -> Option<f32> {
    cands
        .binary_search_by_key(&key, |c| c.key)
        .ok()
        .map(|n| cands[n].ceil)
}

/// Narrow `lo..=hi` to the heights `t` with `|offset + t * slope| <= half`. `false` when no height
/// qualifies because the direction is horizontal and the offset is outside.
fn clip(lo: &mut f32, hi: &mut f32, offset: f32, slope: f32, half: f32) -> bool {
    if slope.abs() < FLAT {
        return offset.abs() <= half;
    }
    let t0 = (-half - offset) / slope;
    let t1 = (half - offset) / slope;
    let (first, last) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
    *lo = det_max(*lo, first);
    *hi = det_min(*hi, last);
    true
}

fn positive(value: f32) -> bool {
    value.is_finite() && value > 0.0
}

impl Prepared {
    /// Check `footprint` and find its axes and cell range on a grid of `cell` meters.
    fn new(source: u32, footprint: &Footprint, cell: f32) -> Self {
        let mut out = Self {
            source,
            valid: false,
            min_ix: 0,
            max_ix: -1,
            min_iz: 0,
            max_iz: -1,
            a: Vec3::ZERO,
            b: Vec3::ZERO,
            c: Vec3::ZERO,
        };
        let moving = footprint.position.is_finite()
            && footprint.linear_velocity.is_finite()
            && footprint.angular_velocity.is_finite();
        if !moving {
            return out;
        }
        // Half extents of the shape along world X and Z, or the plate's own range.
        let (min_x, max_x, min_z, max_z) = match footprint.shape {
            FootprintShape::Wheel {
                axle,
                radius,
                half_width,
            } => {
                let a = if axle.is_finite() {
                    axle.normalize()
                } else {
                    Vec3::ZERO
                };
                if a == Vec3::ZERO || !positive(radius) || !positive(half_width) {
                    return out;
                }
                out.a = a;
                let ex = radius * sqrt(det_max(1.0 - a.x * a.x, 0.0)) + half_width * a.x.abs();
                let ez = radius * sqrt(det_max(1.0 - a.z * a.z, 0.0)) + half_width * a.z.abs();
                (-ex, ex, -ez, ez)
            }
            FootprintShape::TrackPad {
                forward,
                up,
                half_length,
                half_width,
                half_height,
                belt_speed,
            } => {
                let finite = forward.is_finite() && up.is_finite() && belt_speed.is_finite();
                let f = if finite { forward.normalize() } else { Vec3::ZERO };
                let u = (up - up.dot(f) * f).normalize();
                let sized = positive(half_length) && positive(half_width) && positive(half_height);
                if !finite || f == Vec3::ZERO || u == Vec3::ZERO || !sized {
                    return out;
                }
                let side = f.cross(u);
                out.a = f;
                out.b = u;
                out.c = side;
                let ex = half_length * f.x.abs() + half_height * u.x.abs() + half_width * side.x.abs();
                let ez = half_length * f.z.abs() + half_height * u.z.abs() + half_width * side.z.abs();
                (-ex, ex, -ez, ez)
            }
            FootprintShape::Convex {
                forward,
                up,
                verts,
                count,
            } => {
                let count = usize::from(count);
                let finite = forward.is_finite() && up.is_finite();
                let n = if finite { up.normalize() } else { Vec3::ZERO };
                let f = (forward - forward.dot(n) * n).normalize();
                let counted = (3..=MAX_FOOTPRINT_VERTS).contains(&count);
                if !finite || !counted || n.y < MIN_PLATE_UP || f == Vec3::ZERO {
                    return out;
                }
                let side = f.cross(n);
                out.a = f;
                out.b = n;
                out.c = side;
                let mut range = (f32::INFINITY, f32::NEG_INFINITY, f32::INFINITY, f32::NEG_INFINITY);
                for corner in verts.iter().take(count) {
                    let x = corner[0] * f.x + corner[1] * side.x;
                    let z = corner[0] * f.z + corner[1] * side.z;
                    range = (
                        det_min(range.0, x),
                        det_max(range.1, x),
                        det_min(range.2, z),
                        det_max(range.3, z),
                    );
                }
                range
            }
        };
        let lo_x = ((footprint.position.x + min_x) / cell).ceil();
        let hi_x = ((footprint.position.x + max_x) / cell).floor();
        let lo_z = ((footprint.position.z + min_z) / cell).ceil();
        let hi_z = ((footprint.position.z + max_z) / cell).floor();
        // A few tiles stay free at the edge of the index range, so the ring of neighbors never needs a
        // tile that crosses it; the limit is a multiple of 16 and so exact in `f32`. The comparisons
        // are written so that a value that is not finite fails them.
        let limit = (MAX_INDEX - 64) as f32;
        let span_x = hi_x - lo_x;
        let span_z = hi_z - lo_z;
        let inside = lo_x >= -limit && hi_x <= limit && lo_z >= -limit && hi_z <= limit;
        let small = span_x <= MAX_SPAN
            && span_z <= MAX_SPAN
            && (det_max(span_x, 0.0) + 1.0) * (det_max(span_z, 0.0) + 1.0) <= MAX_BOX_CELLS;
        if !(inside && small) {
            return out;
        }
        out.valid = true;
        out.min_ix = lo_x as i32;
        out.max_ix = hi_x as i32;
        out.min_iz = lo_z as i32;
        out.max_iz = hi_z as i32;
        out
    }

    /// Whether the footprint has a cell under it.
    const fn has_cells(&self) -> bool {
        self.valid && self.min_ix <= self.max_ix && self.min_iz <= self.max_iz
    }

    /// Cells in the footprint's bounding rectangle.
    const fn box_cells(&self) -> usize {
        if !self.has_cells() {
            return 0;
        }
        ((self.max_ix - self.min_ix + 1) as usize) * ((self.max_iz - self.min_iz + 1) as usize)
    }

    /// The height of the footprint's lowest surface point over world `(x, z)`, if it is over it.
    fn ceiling(&self, footprint: &Footprint, x: f32, z: f32) -> Option<f32> {
        let center = footprint.position;
        let d0 = Vec3::new(x - center.x, 0.0, z - center.z);
        let mut lo = f32::NEG_INFINITY;
        let mut hi = f32::INFINITY;
        match footprint.shape {
            FootprintShape::Wheel {
                radius, half_width, ..
            } => {
                // A point at height `t` over the cell is inside the cylinder when its distance from
                // the axle is within the radius (a quadratic in `t`) and it lies between the two
                // faces (a slab in `t`).
                let a = self.a;
                let along = d0.dot(a);
                let radial = d0.length_squared() - along * along - radius * radius;
                let quad = 1.0 - a.y * a.y;
                if quad < FLAT {
                    if radial > 0.0 {
                        return None;
                    }
                } else {
                    let half = along * a.y;
                    let disc = half * half - quad * radial;
                    if disc < 0.0 {
                        return None;
                    }
                    let root = sqrt(disc);
                    lo = (half - root) / quad;
                    hi = (half + root) / quad;
                }
                if !clip(&mut lo, &mut hi, along, a.y, half_width) {
                    return None;
                }
            }
            FootprintShape::TrackPad {
                half_length,
                half_width,
                half_height,
                ..
            } => {
                let inside = clip(&mut lo, &mut hi, d0.dot(self.a), self.a.y, half_length)
                    && clip(&mut lo, &mut hi, d0.dot(self.b), self.b.y, half_height)
                    && clip(&mut lo, &mut hi, d0.dot(self.c), self.c.y, half_width);
                if !inside {
                    return None;
                }
            }
            FootprintShape::Convex { verts, count, .. } => {
                // The plate's plane over the cell, then the point's plate coordinates against every
                // edge of the counter-clockwise outline.
                let t = -d0.dot(self.b) / self.b.y;
                let q = Vec3::new(d0.x, t, d0.z);
                let (u, w) = (q.dot(self.a), q.dot(self.c));
                let count = usize::from(count);
                for (n, from) in verts.iter().take(count).enumerate() {
                    let to = verts[(n + 1) % count];
                    let cross = (to[0] - from[0]) * (w - from[1]) - (to[1] - from[1]) * (u - from[0]);
                    if cross < 0.0 {
                        return None;
                    }
                }
                lo = t;
                hi = t;
            }
        }
        if lo <= hi && lo.is_finite() {
            Some(center.y + lo)
        } else {
            None
        }
    }

    /// The direction the soil's pressure pushes the footprint at the contact point `arm` from its
    /// position, scaled to a unit component along the cell's `normal`.
    ///
    /// Pressure acts along the footprint's own surface: through the axle on a wheel's tread, along the
    /// axle on a wheel's face, and along the up axis of a pad or a plate. On a wheel that leaves the
    /// axle free of any torque from the pressure and gives the wall of a rut a horizontal push, which
    /// is what holds a wheel at rest in its rut and what resists one that rolls.
    fn thrust(&self, footprint: &Footprint, arm: Vec3, normal: Vec3) -> Vec3 {
        let inward = match footprint.shape {
            FootprintShape::Wheel { radius, .. } => {
                let along = arm.dot(self.a);
                let radial = arm - along * self.a;
                let reach = radial.length();
                if reach > TREAD * radius {
                    (-1.0 / reach) * radial
                } else if along > 0.0 {
                    -self.a
                } else {
                    self.a
                }
            }
            FootprintShape::TrackPad { .. } | FootprintShape::Convex { .. } => self.b,
        };
        let facing = inward.dot(normal);
        if facing > 0.0 {
            (1.0 / det_max(facing, MIN_FACING)) * inward
        } else {
            normal
        }
    }

    /// Push a candidate for every cell under the footprint.
    fn emit(&self, footprint: &Footprint, rank: u32, cell: f32, out: &mut Vec<Cand>) {
        if !self.has_cells() {
            return;
        }
        for iz in self.min_iz..=self.max_iz {
            let z = iz as f32 * cell;
            for ix in self.min_ix..=self.max_ix {
                if let Some(ceil) = self.ceiling(footprint, ix as f32 * cell, z) {
                    out.push(Cand {
                        key: cell_key(ix, iz),
                        ceil,
                        rank,
                        ix,
                        iz,
                    });
                }
            }
        }
    }

    /// Longitudinal slip of the footprint: rim or belt speed against travel speed.
    fn slip_ratio(&self, footprint: &Footprint) -> f32 {
        let (drive, travel) = match footprint.shape {
            FootprintShape::Wheel { radius, .. } => {
                let forward = Vec3::Y.cross(self.a).normalize();
                (
                    -footprint.angular_velocity.dot(self.a) * radius,
                    footprint.linear_velocity.dot(forward),
                )
            }
            FootprintShape::TrackPad { belt_speed, .. } => {
                (belt_speed, footprint.linear_velocity.dot(self.a))
            }
            FootprintShape::Convex { .. } => return 0.0,
        };
        let reference = if drive.abs() >= travel.abs() {
            drive
        } else {
            travel
        };
        if reference.abs() < 1.0e-4 {
            return 0.0;
        }
        det_clamp((drive - travel) / reference, -1.0, 1.0)
    }
}

/// The root of `i`'s set, halving the path on the way.
fn find_root(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        let up = parent[parent[i as usize] as usize];
        parent[i as usize] = up;
        i = up;
    }
    i
}

/// Join the sets of `a` and `b`. The smaller index becomes the root, so a root is always the first
/// contact of its patch in key order.
fn join(parent: &mut [u32], a: u32, b: u32) {
    let (ra, rb) = (find_root(parent, a), find_root(parent, b));
    if ra != rb {
        let (root, child) = if ra < rb { (ra, rb) } else { (rb, ra) };
        parent[child as usize] = root;
    }
}

/// Twice the signed area of the triangle `a, b, c`.
fn turn(a: [i32; 2], b: [i32; 2], c: [i32; 2]) -> i64 {
    let (abx, aby) = (
        i64::from(b[0]) - i64::from(a[0]),
        i64::from(b[1]) - i64::from(a[1]),
    );
    let (acx, acy) = (
        i64::from(c[0]) - i64::from(a[0]),
        i64::from(c[1]) - i64::from(a[1]),
    );
    abx * acy - aby * acx
}

/// Perimeter over twice the area of the convex hull of one patch's cells, each cell taken as a square
/// of `cell` meters. `points` are sorted by `(ix, iz)`.
///
/// The hull of the nodes is found in integers, then widened by half a cell on every side: the area
/// grows by the hull's extent along X and along Z plus one cell, the perimeter by four cell sides. A
/// rectangle of cells gets exactly its own area and perimeter.
fn patch_ratio(points: &[PatchPoint], hull: &mut Vec<[i32; 2]>, cell: f32) -> f32 {
    hull.clear();
    if points.len() > 1 {
        for p in points {
            let at = [p.ix, p.iz];
            while hull.len() >= 2 && turn(hull[hull.len() - 2], hull[hull.len() - 1], at) <= 0 {
                hull.pop();
            }
            hull.push(at);
        }
        let lower = hull.len() + 1;
        for p in points.iter().rev().skip(1) {
            let at = [p.ix, p.iz];
            while hull.len() >= lower && turn(hull[hull.len() - 2], hull[hull.len() - 1], at) <= 0 {
                hull.pop();
            }
            hull.push(at);
        }
        hull.pop();
    }
    let mut doubled_area = 0_i64;
    let mut perimeter = 0.0_f32;
    let (mut min_x, mut max_x, mut min_z, mut max_z) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
    for (n, &at) in hull.iter().enumerate() {
        let to = hull[(n + 1) % hull.len()];
        doubled_area += turn(hull[0], at, to);
        let (dx, dz) = ((to[0] - at[0]) as f32, (to[1] - at[1]) as f32);
        perimeter += sqrt(dx * dx + dz * dz);
        min_x = min_x.min(at[0]);
        max_x = max_x.max(at[0]);
        min_z = min_z.min(at[1]);
        max_z = max_z.max(at[1]);
    }
    let extent = if hull.is_empty() {
        0
    } else {
        (max_x - min_x) + (max_z - min_z)
    };
    let area_cells = 0.5 * doubled_area.abs() as f32 + extent as f32 + 1.0;
    (perimeter + 4.0) / (2.0 * cell * area_cells)
}

impl SoilGrid {
    /// Advance the soil by one fixed step of `dt` seconds under `footprints`.
    ///
    /// `results` is cleared and gets one entry per footprint, in the order of the list. `surface`
    /// gives the undisturbed ground of tiles the step touches for the first time, and `math` the
    /// powers, exponentials and tangents. The state after the step and every result are the same for
    /// any order of `footprints`, as long as footprints that share an id are not equal in every
    /// other field.
    ///
    /// # Errors
    /// [`SoilError::BadStep`] when `dt` is not a finite positive number; the grid is then unchanged.
    pub fn step<M: DetMath + ?Sized, S: SoilSurface + ?Sized>(
        &mut self,
        math: &M,
        surface: &S,
        dt: f32,
        footprints: &[Footprint],
        results: &mut Vec<FootprintResult>,
    ) -> Result<SoilStepReport, SoilError> {
        self.run(math, surface, dt, footprints, results, None)
    }

    /// [`SoilGrid::step`] with the search for cells under the footprints spread over up to `workers`
    /// tasks of `executor`. The state and the results are the same as for [`SoilGrid::step`], for
    /// every worker count.
    ///
    /// # Errors
    /// As [`SoilGrid::step`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the step's inputs plus the executor and its worker count; a bundle would only move them"
    )]
    pub fn step_with<M: DetMath + ?Sized, S: SoilSurface + ?Sized>(
        &mut self,
        math: &M,
        surface: &S,
        dt: f32,
        footprints: &[Footprint],
        results: &mut Vec<FootprintResult>,
        executor: &dyn TaskExecutor,
        workers: usize,
    ) -> Result<SoilStepReport, SoilError> {
        self.run(math, surface, dt, footprints, results, Some((executor, workers)))
    }

    fn run<M: DetMath + ?Sized, S: SoilSurface + ?Sized>(
        &mut self,
        math: &M,
        surface: &S,
        dt: f32,
        footprints: &[Footprint],
        results: &mut Vec<FootprintResult>,
        parallel: Option<(&dyn TaskExecutor, usize)>,
    ) -> Result<SoilStepReport, SoilError> {
        let timed = dt.is_finite() && dt > 0.0;
        if !timed {
            return Err(SoilError::BadStep);
        }
        let _span = tracing::trace_span!("soft_soil_step", footprints = footprints.len()).entered();
        let mut report = SoilStepReport::default();
        // The lists leave the grid for the step so its tiles can be borrowed beside them.
        let mut scratch = core::mem::take(&mut self.scratch);
        let s = &mut scratch;
        self.tick += 1;
        results.clear();
        results.resize(footprints.len(), FootprintResult::default());

        prepare(s, footprints, self.config.cell_size, &mut report);
        self.touch_tiles(s, surface, &mut report);
        gather_candidates(s, footprints, self.config.cell_size, parallel);
        self.find_contacts(s, &mut report);
        build_patches(s, self.config.cell_size);
        report.patches = s.patches.len() as u32;
        self.press(s, math, footprints, dt);
        self.release(s);
        if self.config.displacement {
            self.displace(s, math, surface, &mut report);
        }
        for (rank, prepared) in s.prepared.iter().enumerate() {
            let footprint = &footprints[prepared.source as usize];
            results[prepared.source as usize] = s.accum[rank].result(prepared, footprint, dt);
        }
        self.scratch = scratch;
        Ok(report)
    }

    /// Mark the tiles under and around the footprints as used, and build the missing ones.
    fn touch_tiles<S: SoilSurface + ?Sized>(
        &mut self,
        s: &mut Scratch,
        surface: &S,
        report: &mut SoilStepReport,
    ) {
        // A footprint needs the tiles of its cells and of the ring of cells around them, which takes
        // the soil it displaces.
        let tile_range = |p: &Prepared| {
            (
                (p.min_ix - 1) >> TILE_SHIFT,
                (p.max_ix + 1) >> TILE_SHIFT,
                (p.min_iz - 1) >> TILE_SHIFT,
                (p.max_iz + 1) >> TILE_SHIFT,
            )
        };
        let mut need = 0_usize;
        for p in s.prepared.iter().filter(|p| p.has_cells()) {
            let (x0, x1, z0, z1) = tile_range(p);
            need += ((x1 - x0 + 1) as usize) * ((z1 - z0 + 1) as usize);
        }
        s.tiles_needed.clear();
        ensure(&mut s.tiles_needed, need);
        for p in s.prepared.iter().filter(|p| p.has_cells()) {
            let (x0, x1, z0, z1) = tile_range(p);
            for tz in z0..=z1 {
                for tx in x0..=x1 {
                    s.tiles_needed
                        .push(tile_of(cell_key(tx << TILE_SHIFT, tz << TILE_SHIFT)));
                }
            }
        }
        s.tiles_needed.sort_unstable();
        s.tiles_needed.dedup();
        // Every tile already held is marked before any is built, so a tile needed by this step is
        // never the one evicted to make room.
        for tile in &s.tiles_needed {
            if let Some(&slot) = self.index.get(tile) {
                self.tiles[slot as usize].last_touch = self.tick;
            }
        }
        for &tile in &s.tiles_needed {
            if !self.index.contains_key(&tile) {
                let (_, created, evicted) = self.find_or_create(surface, tile);
                report.tiles_created += u32::from(created);
                report.tiles_evicted += u32::from(evicted);
            }
        }
    }

    /// From the cells under the footprints, keep those the footprint presses on.
    fn find_contacts(&self, s: &mut Scratch, report: &mut SoilStepReport) {
        s.contacts.clear();
        ensure(&mut s.contacts, s.cands.len());
        let stiffness = self.config.params.elastic_stiffness;
        let mut cursor = Cursor::new();
        for cand in &s.cands {
            let Some(slot) = self.find(&mut cursor, tile_of(cand.key)) else {
                report.cells_dropped += 1;
                continue;
            };
            let soil = &self.tiles[slot as usize].cells[local_of(cand.key)];
            let sinkage = soil.normal.y * (soil.base + soil.fill - cand.ceil);
            let trial = stiffness * (sinkage - soil.plastic);
            if trial > 0.0 {
                s.contacts.push(Contact {
                    key: cand.key,
                    ix: cand.ix,
                    iz: cand.iz,
                    slot,
                    rank: cand.rank,
                    patch: 0,
                    ceil: cand.ceil,
                    sinkage,
                    trial,
                    dplastic: 0.0,
                });
            }
        }
        report.contact_cells = s.contacts.len() as u32;
    }

    /// Apply the pressure and shear laws to every contact cell and sum the forces per footprint.
    fn press<M: DetMath + ?Sized>(&mut self, s: &mut Scratch, math: &M, footprints: &[Footprint], dt: f32) {
        let SoilParams {
            cohesive_modulus,
            frictional_modulus,
            sinkage_exponent,
            cohesion,
            friction_angle,
            shear_modulus,
            elastic_stiffness,
            damping,
            bulldozing_angle: _,
        } = self.config.params;
        let tan_phi = DetMath::tan(math, friction_angle);
        let cell = self.config.cell_size;
        let cell_area = cell * cell;
        let slip_cap = SLIP_CAP * shear_modulus;
        s.accum.clear();
        s.accum.resize(s.prepared.len(), Accum::default());
        for contact in &mut s.contacts {
            let patch = &mut s.patches[contact.patch as usize];
            let prepared = &s.prepared[contact.rank as usize];
            let footprint = &footprints[prepared.source as usize];
            let soil = &mut self.tiles[contact.slot as usize].cells[local_of(contact.key)];
            let normal = soil.normal;
            let sinkage = contact.sinkage;

            // Normal pressure. Below the yield pressure the cell is on its elastic line. Past it the
            // first-loading curve takes over where it lies below the line, and leaves the plastic
            // sinkage from which the line would reach the same pressure.
            let mut pressure = contact.trial;
            let mut tangent = elastic_stiffness;
            if contact.trial > soil.yield_pressure {
                let curve = (cohesive_modulus * patch.oob + frictional_modulus)
                    * DetMath::powf(math, sinkage, sinkage_exponent);
                if curve < contact.trial {
                    pressure = curve;
                    tangent = det_min(sinkage_exponent * curve / sinkage, elastic_stiffness);
                    let plastic = det_max(soil.plastic, sinkage - curve / elastic_stiffness);
                    contact.dplastic = plastic - soil.plastic;
                    soil.plastic = plastic;
                }
                soil.yield_pressure = pressure;
            }
            soil.elastic = det_max(sinkage - soil.plastic, 0.0);
            patch.moved += contact.dplastic / normal.y;

            // Velocity of the footprint's surface over the cell. Its part along the pressure direction
            // is how fast the surface rises over the cell; its part in the ground plane is the sliding.
            let point = Vec3::new(contact.ix as f32 * cell, contact.ceil, contact.iz as f32 * cell);
            let arm = point - footprint.position;
            let thrust = prepared.thrust(footprint, arm, normal);
            let mut velocity = footprint.linear_velocity + footprint.angular_velocity.cross(arm);
            if let FootprintShape::TrackPad { belt_speed, .. } = footprint.shape {
                velocity -= belt_speed * prepared.a;
            }
            let closing = velocity.dot(thrust);
            let sliding = velocity - velocity.dot(normal) * normal;
            let slide_speed = sliding.length();
            let loaded = det_max(pressure - closing * damping, 0.0);

            // Shear: slip grows with the sliding, the stress follows the slip up to the strength, and
            // a viscous part resists the sliding itself so a footprint at rest settles.
            let mut slip = soil.shear + dt * sliding;
            let mut slip_length = slip.length();
            if slip_length > slip_cap {
                slip = (slip_cap / slip_length) * slip;
                slip_length = slip_cap;
            }
            soil.shear = slip;
            let strength = cohesion + loaded * tan_phi;
            let mut stress = -damping * sliding;
            if slip_length > 1.0e-12 {
                let mobilized = -DetMath::exp_m1(math, -slip_length / shear_modulus);
                stress -= (strength * mobilized / slip_length) * slip;
            }
            let stress_length = stress.length();
            if stress_length > strength {
                stress = (strength / stress_length) * stress;
            }

            let area = cell_area / normal.y;
            let force = (loaded * area) * thrust + area * stress;
            let sums = &mut s.accum[contact.rank as usize];
            sums.force += force;
            sums.torque += arm.cross(force);
            sums.area += area;
            sums.sinkage_area += sinkage * area;
            sums.max_sinkage = det_max(sums.max_sinkage, sinkage);
            sums.work += pressure * area * contact.dplastic;
            sums.slip_area += slide_speed * area;
            sums.stiffness += tangent * area;
            sums.unloading += elastic_stiffness * area;
            sums.damping += damping * area;
            sums.cells += 1;
        }
    }

    /// Clear the elastic sinkage and the slip of every cell that was in contact in the last step and
    /// is not now, then remember this step's contact cells.
    fn release(&mut self, s: &mut Scratch) {
        s.released.clear();
        ensure(&mut s.released, self.prev_contacts.len());
        let mut cursor = Cursor::new();
        let mut at = 0;
        for &key in &self.prev_contacts {
            while at < s.contacts.len() && s.contacts[at].key < key {
                at += 1;
            }
            if at < s.contacts.len() && s.contacts[at].key == key {
                continue;
            }
            if let Some(slot) = self.find(&mut cursor, tile_of(key)) {
                let soil = &mut self.tiles[slot as usize].cells[local_of(key)];
                soil.elastic = 0.0;
                soil.shear = Vec3::ZERO;
                s.released.push(key);
            }
        }
        self.prev_contacts.clear();
        ensure(&mut self.prev_contacts, s.contacts.len());
        self.prev_contacts.extend(s.contacts.iter().map(|c| c.key));
    }
}

impl Accum {
    /// The result of the footprint these sums belong to.
    fn result(&self, prepared: &Prepared, footprint: &Footprint, dt: f32) -> FootprintResult {
        if self.cells == 0 {
            return FootprintResult::default();
        }
        let linear = footprint.linear_velocity;
        let travel = sqrt(linear.x * linear.x + linear.z * linear.z) * dt;
        FootprintResult {
            force: self.force,
            torque: self.torque,
            contact_area: self.area,
            mean_sinkage: self.sinkage_area / self.area,
            max_sinkage: self.max_sinkage,
            motion_resistance: if travel > 1.0e-6 { self.work / travel } else { 0.0 },
            slip_ratio: prepared.slip_ratio(footprint),
            slip_speed: self.slip_area / self.area,
            normal_stiffness: self.stiffness,
            unloading_stiffness: self.unloading,
            normal_damping: self.damping,
            cells: self.cells,
        }
    }
}

/// Put the footprints in id order (ties: by their other fields) and check each one.
fn prepare(s: &mut Scratch, footprints: &[Footprint], cell: f32, report: &mut SoilStepReport) {
    s.order.clear();
    ensure(&mut s.order, footprints.len());
    s.order.extend(0..footprints.len() as u32);
    s.order.sort_unstable_by(|&a, &b| {
        let (fa, fb) = (&footprints[a as usize], &footprints[b as usize]);
        match fa.id.cmp(&fb.id) {
            Ordering::Equal => fa.bits().cmp(&fb.bits()),
            other => other,
        }
    });
    s.prepared.clear();
    ensure(&mut s.prepared, footprints.len());
    for &source in &s.order {
        let prepared = Prepared::new(source, &footprints[source as usize], cell);
        report.footprints_rejected += u32::from(!prepared.valid);
        s.prepared.push(prepared);
    }
}

/// List every cell under a footprint with the footprint's height over it, one entry per cell in key
/// order. Where footprints overlap the lowest one keeps the cell (ties: the first in id order).
fn gather_candidates(
    s: &mut Scratch,
    footprints: &[Footprint],
    cell: f32,
    parallel: Option<(&dyn TaskExecutor, usize)>,
) {
    let need: usize = s.prepared.iter().map(Prepared::box_cells).sum();
    s.cands.clear();
    ensure(&mut s.cands, need);
    let tasks = s.prepared.len().div_ceil(CHUNK);
    let workers = parallel.map_or(1, |(executor, workers)| {
        workers
            .min(executor.max_concurrency())
            .min(tasks)
            .min(MAX_WORKERS)
    });
    match parallel {
        Some((executor, _)) if workers > 1 => {
            if s.chunks.len() < tasks {
                s.chunks.resize_with(tasks, Mutex::default);
            }
            let next = AtomicUsize::new(0);
            let prepared = &s.prepared;
            let lists = &s.chunks;
            // Each task fills its own list; which worker takes which task changes nothing, because
            // the lists are joined in task order and then sorted on a total order.
            executor.run_workers(workers, &|_worker| {
                loop {
                    let task = next.fetch_add(1, AtomicOrdering::Relaxed);
                    if task >= tasks {
                        break;
                    }
                    let mut list = lists[task].lock().unwrap_or_else(PoisonError::into_inner);
                    list.clear();
                    let start = task * CHUNK;
                    let end = (start + CHUNK).min(prepared.len());
                    for (offset, p) in prepared[start..end].iter().enumerate() {
                        p.emit(
                            &footprints[p.source as usize],
                            (start + offset) as u32,
                            cell,
                            &mut list,
                        );
                    }
                }
            });
            for list in &s.chunks[..tasks] {
                s.cands
                    .extend_from_slice(&list.lock().unwrap_or_else(PoisonError::into_inner));
            }
        }
        _ => {
            for (rank, p) in s.prepared.iter().enumerate() {
                p.emit(&footprints[p.source as usize], rank as u32, cell, &mut s.cands);
            }
        }
    }
    s.cands.sort_unstable_by(|a, b| {
        a.key
            .cmp(&b.key)
            .then_with(|| total_cmp(a.ceil, b.ceil))
            .then_with(|| a.rank.cmp(&b.rank))
    });
    s.cands.dedup_by_key(|c| c.key);
}

/// Group the contact cells into patches (cells of one footprint joined along X or Z) and find each
/// patch's perimeter over twice its area.
fn build_patches(s: &mut Scratch, cell: f32) {
    let count = s.contacts.len();
    s.parent.clear();
    ensure(&mut s.parent, count);
    s.parent.extend(0..count as u32);
    for i in 0..count {
        let contact = s.contacts[i];
        let before = &s.contacts[..i];
        // Both neighbors have smaller keys, so they are earlier in the list; the one along X is
        // usually the entry just before.
        let west = cell_key(contact.ix - 1, contact.iz);
        let west_at = match before.last() {
            Some(last) if last.key == west => Some(i - 1),
            _ => before.binary_search_by_key(&west, |c| c.key).ok(),
        };
        let north = cell_key(contact.ix, contact.iz - 1);
        let north_at = before.binary_search_by_key(&north, |c| c.key).ok();
        for at in [west_at, north_at].into_iter().flatten() {
            if before[at].rank == contact.rank {
                join(&mut s.parent, i as u32, at as u32);
            }
        }
    }
    s.patches.clear();
    ensure(&mut s.patches, count);
    s.points.clear();
    ensure(&mut s.points, count);
    for i in 0..count {
        let root = find_root(&mut s.parent, i as u32) as usize;
        let patch = if root == i {
            s.patches.push(Patch {
                oob: 0.0,
                moved: 0.0,
                boundary: 0,
            });
            (s.patches.len() - 1) as u32
        } else {
            s.contacts[root].patch
        };
        let contact = &mut s.contacts[i];
        contact.patch = patch;
        s.points.push(PatchPoint {
            patch,
            ix: contact.ix,
            iz: contact.iz,
        });
    }
    s.points.sort_unstable();
    s.hull.clear();
    ensure(&mut s.hull, count + 2);
    for group in s.points.chunk_by(|a, b| a.patch == b.patch) {
        s.patches[group[0].patch as usize].oob = patch_ratio(group, &mut s.hull, cell);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PinnedLibm;
    use crate::soft_soil::{FlatSurface, SoilGridConfig};

    fn points(cells: &[(i32, i32)]) -> Vec<PatchPoint> {
        let mut list: Vec<PatchPoint> = cells
            .iter()
            .map(|&(ix, iz)| PatchPoint { patch: 0, ix, iz })
            .collect();
        list.sort_unstable();
        list
    }

    #[test]
    fn patch_ratio_is_exact_for_rectangles_and_lines() {
        let mut hull = Vec::new();
        // One cell: area c^2, perimeter 4c.
        let one = patch_ratio(&points(&[(3, 3)]), &mut hull, 0.1);
        assert!((one - 4.0 * 0.1 / (2.0 * 0.01)).abs() < 1.0e-4);
        // A row of five cells: 5c by c.
        let row = patch_ratio(&points(&[(0, 0), (1, 0), (2, 0), (3, 0), (4, 0)]), &mut hull, 0.1);
        assert!((row - 1.2 / (2.0 * 0.05)).abs() < 1.0e-4);
        // A 3 by 2 block with an inner point order that needs the hull.
        let block = patch_ratio(
            &points(&[(0, 0), (1, 0), (2, 0), (0, 1), (1, 1), (2, 1)]),
            &mut hull,
            0.1,
        );
        assert!((block - 1.0 / (2.0 * 0.06)).abs() < 1.0e-4);
    }

    #[test]
    fn plate_outline_is_checked_and_stored_counter_clockwise() {
        let square = [[-1.0, -1.0], [1.0, -1.0], [1.0, 1.0], [-1.0, 1.0]];
        let mut reversed = square;
        reversed.reverse();
        let a = Footprint::plate(1, Vec3::ZERO, Vec3::X, Vec3::Y, &square).expect("convex");
        let b = Footprint::plate(1, Vec3::ZERO, Vec3::X, Vec3::Y, &reversed).expect("convex");
        let (FootprintShape::Convex { verts: va, .. }, FootprintShape::Convex { verts: vb, .. }) =
            (a.shape, b.shape)
        else {
            panic!("plates");
        };
        assert_eq!(va[..4], square);
        assert_eq!(vb[..4], square);
        let dart = [[0.0, 0.0], [2.0, 0.0], [0.5, 0.5], [0.0, 2.0]];
        assert_eq!(
            Footprint::plate(1, Vec3::ZERO, Vec3::X, Vec3::Y, &dart).err(),
            Some(SoilError::BadFootprint)
        );
        let line = [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0]];
        assert_eq!(
            Footprint::plate(1, Vec3::ZERO, Vec3::X, Vec3::Y, &line).err(),
            Some(SoilError::BadFootprint)
        );
        assert!(Footprint::plate(1, Vec3::ZERO, Vec3::X, Vec3::Y, &square[..2]).is_err());
        let nan = [[0.0, 0.0], [1.0, f32::NAN], [0.0, 1.0]];
        assert!(Footprint::plate(1, Vec3::ZERO, Vec3::X, Vec3::Y, &nan).is_err());
    }

    #[test]
    fn ceilings_match_the_shapes() {
        let wheel = Footprint::wheel(0, Vec3::new(0.0, 0.5, 0.0), Vec3::Z, 0.5, 0.1);
        let p = Prepared::new(0, &wheel, 0.05);
        assert!(p.valid);
        assert_eq!((p.min_ix, p.max_ix, p.min_iz, p.max_iz), (-10, 10, -2, 2));
        assert!(p.ceiling(&wheel, 0.0, 0.0).expect("under the hub").abs() < 1.0e-6);
        let off = p.ceiling(&wheel, 0.3, 0.05).expect("under the rim");
        assert!((off - (0.5 - 0.4)).abs() < 1.0e-6);
        assert!(p.ceiling(&wheel, 0.0, 0.15).is_none());
        assert!(p.ceiling(&wheel, 0.55, 0.0).is_none());

        // A wheel leaning 30 degrees: its lowest point is the lower rim edge.
        let lean = Vec3::new(0.0, 0.5, 0.866_025_4);
        let tilted = Footprint::wheel(0, Vec3::new(0.0, 1.0, 0.0), lean, 0.5, 0.1);
        let p = Prepared::new(0, &tilted, 0.05);
        let mut lowest = f32::INFINITY;
        for iz in p.min_iz..=p.max_iz {
            if let Some(h) = p.ceiling(&tilted, 0.0, iz as f32 * 0.05) {
                lowest = det_min(lowest, h);
            }
        }
        let expected = 1.0 - (0.5 * 0.866_025_4 + 0.1 * 0.5);
        assert!(
            (lowest - expected).abs() < 0.03,
            "lowest {lowest}, rim edge {expected}"
        );

        let pad = Footprint::track_pad(0, Vec3::new(0.0, 0.2, 0.0), Vec3::X, Vec3::Y, 0.3, 0.2, 0.05);
        let p = Prepared::new(0, &pad, 0.05);
        assert!((p.ceiling(&pad, 0.25, -0.15).expect("under the pad") - 0.15).abs() < 1.0e-6);
        assert!(p.ceiling(&pad, 0.35, 0.0).is_none());

        let plate = Footprint::plate(
            0,
            Vec3::new(0.0, 0.3, 0.0),
            Vec3::X,
            Vec3::new(-0.1, 1.0, 0.0),
            &[[-0.2, -0.2], [0.2, -0.2], [0.2, 0.2], [-0.2, 0.2]],
        )
        .expect("convex");
        let p = Prepared::new(0, &plate, 0.05);
        // The plane through the center with normal (-0.1, 1, 0) rises by 0.1 per meter of X.
        assert!((p.ceiling(&plate, 0.1, 0.0).expect("under the plate") - 0.31).abs() < 1.0e-6);
        assert!(p.ceiling(&plate, 0.25, 0.0).is_none());
    }

    #[test]
    fn bad_footprints_are_skipped_with_a_zero_result() {
        let mut grid = SoilGrid::new(SoilGridConfig::new(SoilParams::LOAM)).expect("valid");
        let good = Footprint::wheel(1, Vec3::new(0.0, 0.35, 0.0), Vec3::Z, 0.4, 0.15);
        let list = [
            Footprint::wheel(2, Vec3::new(f32::NAN, 0.35, 0.0), Vec3::Z, 0.4, 0.15),
            good,
            Footprint::wheel(3, Vec3::new(0.0, 0.35, 4.0), Vec3::ZERO, 0.4, 0.15),
            Footprint::wheel(4, Vec3::new(0.0, 0.35, 8.0), Vec3::Z, -0.4, 0.15),
            Footprint::wheel(5, Vec3::new(1.0e12, 0.35, 0.0), Vec3::Z, 0.4, 0.15),
            Footprint::wheel(6, Vec3::new(0.0, 0.35, 12.0), Vec3::Z, 400.0, 0.15),
            Footprint::track_pad(7, Vec3::new(0.0, 0.0, 16.0), Vec3::X, Vec3::X, 0.3, 0.2, 0.05),
        ];
        let mut out = Vec::new();
        let report = grid
            .step(&PinnedLibm, &FlatSurface(0.0), 1.0 / 60.0, &list, &mut out)
            .expect("valid step");
        assert_eq!(report.footprints_rejected, 6);
        assert_eq!(out.len(), list.len());
        for (n, result) in out.iter().enumerate() {
            assert_eq!(*result == FootprintResult::default(), n != 1, "footprint {n}");
        }
        assert!(out[1].force.y > 0.0 && out[1].cells > 0);
        assert_eq!(
            grid.step(&PinnedLibm, &FlatSurface(0.0), 0.0, &list, &mut out)
                .err(),
            Some(SoilError::BadStep)
        );
        assert_eq!(grid.tick(), 1);
    }

    #[test]
    fn wheel_pressure_passes_through_the_axle() {
        let mut grid = SoilGrid::new(SoilGridConfig::new(SoilParams::LOAM)).expect("valid");
        let mut out = Vec::new();
        let dt = 1.0 / 60.0;
        let wheel = |x: f32| Footprint::wheel(1, Vec3::new(x, 0.37, 0.0), Vec3::Z, 0.4, 0.15);
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[wheel(0.0)], &mut out)
            .expect("valid step");
        let pressed = out[0];
        assert!(pressed.force.y > 0.0);
        assert!(
            pressed.force.x.abs() < 1.0e-3 * pressed.force.y,
            "a centered wheel is pushed sideways: {:?}",
            pressed.force
        );
        assert!(pressed.torque.z.abs() < 1.0e-3 * pressed.force.y * 0.4);

        // Moved into the front wall of its rut, the wheel is pushed back, and still not turned.
        grid.step(&PinnedLibm, &FlatSurface(0.0), dt, &[wheel(0.02)], &mut out)
            .expect("valid step");
        let shifted = out[0];
        assert!(
            shifted.force.x < -0.01 * shifted.force.y,
            "the rut wall does not push back: {:?}",
            shifted.force
        );
        assert!(
            shifted.torque.z.abs() < 1.0e-3 * shifted.force.y * 0.4,
            "the pressure turns the wheel: {:?}",
            shifted.torque
        );
    }

    #[test]
    fn thrust_follows_the_shape() {
        let wheel = Footprint::wheel(0, Vec3::new(0.0, 0.5, 0.0), Vec3::Z, 0.5, 0.1);
        let p = Prepared::new(0, &wheel, 0.05);
        let under = p.thrust(&wheel, Vec3::new(0.0, -0.5, 0.05), Vec3::Y);
        assert!((under - Vec3::Y).length() < 1.0e-6);
        // 0.3 ahead of the hub the tread rises 3 in 4, so the push is 3/4 back per unit up.
        let ahead = p.thrust(&wheel, Vec3::new(0.3, -0.4, 0.0), Vec3::Y);
        assert!(
            (ahead - Vec3::new(-0.75, 1.0, 0.0)).length() < 1.0e-5,
            "{ahead:?}"
        );
        // Near the wheel's waist the sideways push is capped.
        let steep = p.thrust(&wheel, Vec3::new(0.499, -0.031_607, 0.0), Vec3::Y);
        assert!(steep.length() < 1.0 / MIN_FACING + 1.0e-3, "{steep:?}");

        let up = Vec3::new(-0.6, 0.8, 0.0);
        let pad = Footprint::track_pad(0, Vec3::ZERO, Vec3::new(0.8, 0.6, 0.0), up, 0.3, 0.2, 0.05);
        let p = Prepared::new(0, &pad, 0.05);
        let pushed = p.thrust(&pad, Vec3::new(0.1, -0.1, 0.0), Vec3::Y);
        assert!(
            (pushed - Vec3::new(-0.75, 1.0, 0.0)).length() < 1.0e-5,
            "{pushed:?}"
        );
    }

    #[test]
    fn slip_ratio_reads_drive_and_skid() {
        let rolling = |travel: f32, rim: f32| {
            let wheel = Footprint::wheel(0, Vec3::ZERO, Vec3::Z, 0.5, 0.1)
                .with_velocity(Vec3::new(travel, 0.0, 0.0), Vec3::new(0.0, 0.0, -rim / 0.5));
            Prepared::new(0, &wheel, 0.05).slip_ratio(&wheel)
        };
        assert!(rolling(2.0, 2.0).abs() < 1.0e-6);
        assert!((rolling(1.0, 2.0) - 0.5).abs() < 1.0e-6);
        assert!((rolling(2.0, 1.0) + 0.5).abs() < 1.0e-6);
        assert!((rolling(0.0, 2.0) - 1.0).abs() < 1.0e-6);
        assert!((rolling(2.0, 0.0) + 1.0).abs() < 1.0e-6);
        assert!(rolling(0.0, 0.0).abs() < 1.0e-6);
        let pad = Footprint::track_pad(0, Vec3::ZERO, Vec3::X, Vec3::Y, 0.3, 0.2, 0.05)
            .with_velocity(Vec3::new(1.0, 0.0, 0.0), Vec3::ZERO)
            .with_belt_speed(2.0);
        assert!((Prepared::new(0, &pad, 0.05).slip_ratio(&pad) - 0.5).abs() < 1.0e-6);
    }
}
