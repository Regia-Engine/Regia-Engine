// SPDX-License-Identifier: MPL-2.0
//! Body imprints in loose ground (ADR-16982): a pressed or dragged body lowers the height samples
//! under its footprint and lays the same height, millimeter for millimeter, in a rim around it.
//!
//! Three parts:
//!
//! - [`solve_imprint`], the integer kernel behind [`crate::DeformOp::Imprint`]. It cuts the
//!   footprint samples down to a floor plane and spreads the cut over a ring of rim samples, more
//!   on the side the footprint moves to. What a rim sample cannot take (a height limit, a cave
//!   roof) goes to the other rim samples, and what no rim sample can take is put back under the
//!   footprint, so the sum of sample heights never changes.
//! - [`ImprintRuntime`], which turns [`ImprintContact`]s (footprint, load, slip velocity) into
//!   imprint operations in a fixed order, one journal transaction per fixed step, and then wakes
//!   the sand slump on the windows the operations touched until the rim rests at its angle of
//!   repose.
//! - [`step_terrain_imprint`], the `FixedUpdate` system that feeds the runtime from the
//!   [`ImprintContacts`] queue and announces each settled window once.
//!
//! Every height the runtime writes goes through [`TerrainDeformation`], on the CPU, so undo, save,
//! load and replication see imprints as ordinary journal entries and a replay of the journal gives
//! the same heights without the runtime.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_world_geom::units::m_to_mm;
use thiserror::Error;

use crate::deform::DirtyRect;
use crate::layer_paint::LayerWeightMap;
use crate::layers::TerrainLayers;
use crate::runtime_patch::{PatchTarget, TerrainHeightPatches, TerrainHeightsChanged};
use crate::sampler::TerrainMap;
use crate::sand_slump::{
    MAX_SLUMP_ITERATIONS, SandMaterial, moisture_to_milli, rate_to_q16, sample_terrain_material_ids,
    sand_law_from_settings,
};
use crate::transaction::{
    DeformOpMm, DeformRegion, DeformTargetMeta, MAX_JOURNAL_ENTRIES, MAX_OPS_PER_TRANSACTION,
    TerrainDeformation, edit_cells_for_rect,
};
use crate::{Terrain, TerrainEdits, TerrainPaint};

/// One in the Q14 fixed point used for imprint directions.
pub const IMPRINT_Q14: i32 = 16_384;

/// Largest imprint footprint half size and rim width, in millimeters.
pub const MAX_IMPRINT_EXTENT_MM: i32 = 64_000;

/// Largest floor slope of an imprint in Q16 (two meters of height per meter).
pub const MAX_IMPRINT_SLOPE_Q16: i32 = 2 * 65_536;

/// Most imprint operations one fixed step issues. Further contacts are skipped with
/// [`ImprintSkipReason::TooManyContacts`].
pub const MAX_IMPRINT_OPS_PER_STEP: usize = 128;

/// Most recent skipped contacts [`ImprintRuntime::last_skips`] keeps.
pub const MAX_IMPRINT_SKIPS_KEPT: usize = 64;

/// Rounds in which the kernel offers the cut height to the rim before it gives the rest back.
const SPREAD_ROUNDS: usize = 8;

/// A contact that stays away this long ends its press; the next touch starts a new one.
const RELEASE_US: u64 = 500_000;

/// Samples a wake adds around an operation's bounds, so the slump sees the slope next to it.
const WAKE_MARGIN_CELLS: u32 = 1;

const Q16: i64 = 65_536;

fn hypot_mm(a: i64, b: i64) -> i64 {
    let (a, b) = (i128::from(a), i128::from(b));
    ((a * a + b * b) as u128).isqrt().min(i64::MAX as u128) as i64
}

/// Unit direction of `v` in Q14, or `fallback` when `v` is too short to give a direction.
pub(crate) fn unit_q14(v: [f32; 2], fallback: [i32; 2]) -> [i32; 2] {
    let (x, z) = (f64::from(v[0]), f64::from(v[1]));
    let len2 = x * x + z * z;
    if !len2.is_finite() || len2 <= 1.0e-12 {
        return fallback;
    }
    let len = libm::sqrt(len2);
    let one = f64::from(IMPRINT_Q14);
    [
        (x / len * one).round_ties_even() as i32,
        (z / len * one).round_ties_even() as i32,
    ]
}

/// `v` in Q14 with its length limited to one.
pub(crate) fn push_to_q14(v: [f32; 2]) -> [i32; 2] {
    let (x, z) = (f64::from(v[0]), f64::from(v[1]));
    let len2 = x * x + z * z;
    if !len2.is_finite() {
        return [0, 0];
    }
    let scale = if len2 > 1.0 { 1.0 / libm::sqrt(len2) } else { 1.0 };
    let one = f64::from(IMPRINT_Q14);
    [
        (x * scale * one).round_ties_even() as i32,
        (z * scale * one).round_ties_even() as i32,
    ]
}

// ---------------------------------------------------------------------------
// Kernel
// ---------------------------------------------------------------------------

/// Integer description of one imprint: the fields of [`DeformOpMm::Imprint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImprintShapeMm {
    /// Footprint center `[x_mm, z_mm]`.
    pub center_mm: [i32; 2],
    /// Footprint half sizes along its own axes in millimeters. A disc reads the first value as
    /// its radius.
    pub half_extents_mm: [i32; 2],
    /// Unit direction of the first footprint axis in Q14.
    pub axis_q14: [i32; 2],
    /// `true` for a disc footprint, `false` for a box.
    pub disc: bool,
    /// Floor height at the footprint center in millimeters.
    pub floor_mm: i32,
    /// Floor slope along world X and Z in Q16 (millimeters of height per millimeter).
    pub floor_slope_q16: [i32; 2],
    /// Most that one sample is lowered, in millimeters.
    pub max_cut_mm: i32,
    /// Width of the rim ring in millimeters.
    pub rim_width_mm: i32,
    /// Share of the cut laid evenly around a moving footprint, in Q16.
    pub rim_share_q16: u32,
    /// Push direction in Q14, length `0..=16_384`.
    pub push_q14: [i32; 2],
}

impl ImprintShapeMm {
    /// Distance from the footprint center past which no sample is touched, in millimeters.
    #[must_use]
    pub fn reach_mm(&self) -> i64 {
        self.footprint_reach_mm() + i64::from(self.rim_width_mm.max(0)) + 1
    }

    /// Distance from the center to the farthest footprint point, in millimeters.
    #[must_use]
    pub fn footprint_reach_mm(&self) -> i64 {
        let hx = i64::from(self.half_extents_mm[0].max(0));
        if self.disc {
            hx
        } else {
            hypot_mm(hx, i64::from(self.half_extents_mm[1].max(0)))
        }
    }

    /// Distance from `(x_mm, z_mm)` to the footprint in millimeters: `0` on or inside it, at
    /// least `1` outside.
    #[must_use]
    pub fn distance_mm(&self, x_mm: i64, z_mm: i64) -> i64 {
        let dx = x_mm - i64::from(self.center_mm[0]);
        let dz = z_mm - i64::from(self.center_mm[1]);
        if self.disc {
            let r = i64::from(self.half_extents_mm[0].max(0));
            let d = hypot_mm(dx, dz);
            if i128::from(dx) * i128::from(dx) + i128::from(dz) * i128::from(dz)
                <= i128::from(r) * i128::from(r)
            {
                0
            } else {
                (d - r).max(1)
            }
        } else {
            let (ax, az) = (i128::from(self.axis_q14[0]), i128::from(self.axis_q14[1]));
            let one = i128::from(IMPRINT_Q14);
            let lx = ((i128::from(dx) * ax + i128::from(dz) * az) / one) as i64;
            let lz = ((i128::from(dz) * ax - i128::from(dx) * az) / one) as i64;
            let qx = (lx.abs() - i64::from(self.half_extents_mm[0].max(0))).max(0);
            let qz = (lz.abs() - i64::from(self.half_extents_mm[1].max(0))).max(0);
            if qx == 0 && qz == 0 {
                0
            } else {
                hypot_mm(qx, qz).max(1)
            }
        }
    }

    /// Floor height under `(x_mm, z_mm)` in millimeters.
    #[must_use]
    pub fn floor_at_mm(&self, x_mm: i64, z_mm: i64) -> i64 {
        let dx = i128::from(x_mm - i64::from(self.center_mm[0]));
        let dz = i128::from(z_mm - i64::from(self.center_mm[1]));
        let tilt = (dx * i128::from(self.floor_slope_q16[0]) + dz * i128::from(self.floor_slope_q16[1]))
            .div_euclid(i128::from(Q16));
        i64::from(self.floor_mm) + tilt.clamp(-i128::from(i32::MAX), i128::from(i32::MAX)) as i64
    }

    /// Share weight of a rim sample `distance_mm` outside the footprint. The weight falls to zero
    /// at the outer edge of the ring. A push leans it: at a full push the samples behind the
    /// footprint take nothing, the ones beside it take [`Self::rim_share_q16`] and the ones ahead
    /// take twice the even weight.
    fn rim_weight(&self, x_mm: i64, z_mm: i64, distance_mm: i64) -> i64 {
        let taper = i64::from(self.rim_width_mm) - distance_mm;
        if taper <= 0 {
            return 0;
        }
        let one = i64::from(IMPRINT_Q14);
        let (px, pz) = (i64::from(self.push_q14[0]), i64::from(self.push_q14[1]));
        let push = hypot_mm(px, pz).min(one);
        if push == 0 {
            return taper * one;
        }
        let dx = x_mm - i64::from(self.center_mm[0]);
        let dz = z_mm - i64::from(self.center_mm[1]);
        let dist = hypot_mm(dx, dz).max(1);
        let ahead = ((i128::from(dx) * i128::from(px) + i128::from(dz) * i128::from(pz)) / i128::from(dist))
            .clamp(i128::from(-push), i128::from(push)) as i64;
        let share = i64::from(self.rim_share_q16.min(Q16 as u32));
        let lean =
            (one - push) + ((share * (push + ahead)) >> 16) + (((Q16 - share) * 2 * ahead.max(0)) >> 16);
        taper * lean.max(0)
    }
}

/// One height sample handed to [`solve_imprint`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImprintCell {
    /// Row-major sample index in the terrain map.
    pub idx: u32,
    /// World X of the sample in millimeters.
    pub x_mm: i64,
    /// World Z of the sample in millimeters.
    pub z_mm: i64,
    /// Height before the imprint in millimeters.
    pub cur_mm: i32,
    /// Height change the imprint gives this sample, in millimeters (filled by the kernel).
    pub delta_mm: i32,
}

impl ImprintCell {
    /// A sample with no change yet.
    #[must_use]
    pub const fn new(idx: u32, x_mm: i64, z_mm: i64, cur_mm: i32) -> Self {
        Self {
            idx,
            x_mm,
            z_mm,
            cur_mm,
            delta_mm: 0,
        }
    }
}

/// What one [`solve_imprint`] call moved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImprintSolve {
    /// Samples under the footprint.
    pub footprint_cells: u32,
    /// Rim samples with a share weight above zero.
    pub rim_cells: u32,
    /// Height taken from the footprint samples and laid on the rim, summed over samples, in
    /// millimeters.
    pub moved_mm: i64,
    /// Height first cut and then put back because no rim sample could take it, in millimeters.
    pub returned_mm: i64,
}

/// Raises `cell` by up to `amount` millimeters and returns what it took.
fn raise(cell: &mut ImprintCell, amount: i64, limit: &mut impl FnMut(&ImprintCell, i32) -> i32) -> i64 {
    if amount <= 0 {
        return 0;
    }
    let base = i64::from(cell.cur_mm) + i64::from(cell.delta_mm);
    let candidate = (base + amount).min(i64::from(i32::MAX));
    let allowed = i64::from(limit(cell, candidate as i32)).clamp(base, candidate);
    let taken = allowed - base;
    cell.delta_mm = (i64::from(cell.delta_mm) + taken) as i32;
    taken
}

/// Fills `delta_mm` of every cell for the imprint `shape`.
///
/// `cells` are the samples the imprint may touch, in ascending index order. `limit(cell,
/// candidate_mm)` returns the height the sample may really take when the kernel wants
/// `candidate_mm` (height range, cave roof). The deltas always sum to zero.
pub fn solve_imprint(
    shape: &ImprintShapeMm,
    cells: &mut [ImprintCell],
    mut limit: impl FnMut(&ImprintCell, i32) -> i32,
) -> ImprintSolve {
    let mut out = ImprintSolve::default();
    let rim_width = i64::from(shape.rim_width_mm);
    let max_cut = i64::from(shape.max_cut_mm.max(0));
    let mut pool = 0i64;
    let mut cut: Vec<usize> = Vec::new();
    let mut open: Vec<(usize, i64)> = Vec::new();

    for (i, cell) in cells.iter_mut().enumerate() {
        cell.delta_mm = 0;
        let distance = shape.distance_mm(cell.x_mm, cell.z_mm);
        if distance == 0 {
            out.footprint_cells += 1;
            let cur = i64::from(cell.cur_mm);
            let want = (cur - shape.floor_at_mm(cell.x_mm, cell.z_mm)).clamp(0, max_cut);
            if want == 0 {
                continue;
            }
            let candidate = (cur - want).max(i64::from(i32::MIN));
            let allowed = i64::from(limit(cell, candidate as i32)).clamp(candidate, cur);
            if allowed < cur {
                cell.delta_mm = (allowed - cur) as i32;
                pool += cur - allowed;
                cut.push(i);
            }
        } else if distance < rim_width {
            let weight = shape.rim_weight(cell.x_mm, cell.z_mm, distance);
            if weight > 0 {
                out.rim_cells += 1;
                open.push((i, weight));
            }
        }
    }

    let total_cut = pool;
    for _ in 0..SPREAD_ROUNDS {
        if pool == 0 || open.is_empty() {
            break;
        }
        let total_weight: i128 = open.iter().map(|&(_, w)| i128::from(w)).sum();
        let offered = pool;
        let mut refused = false;
        open.retain(|&(i, weight)| {
            let share = (i128::from(offered) * i128::from(weight) / total_weight) as i64;
            let taken = raise(&mut cells[i], share, &mut limit);
            pool -= taken;
            if taken < share {
                refused = true;
                false
            } else {
                true
            }
        });
        if !refused {
            // Only the rounding remainder is left, less than one millimeter per open sample.
            open.retain(|&(i, _)| {
                if pool == 0 {
                    return true;
                }
                let taken = raise(&mut cells[i], 1, &mut limit);
                pool -= taken;
                taken == 1
            });
        }
    }

    // No rim sample can take the rest: put it back under the footprint, last cut first.
    out.returned_mm = pool;
    for &i in cut.iter().rev() {
        if pool == 0 {
            break;
        }
        let give = pool.min(-i64::from(cells[i].delta_mm));
        cells[i].delta_mm = (i64::from(cells[i].delta_mm) + give) as i32;
        pool -= give;
    }
    out.moved_mm = total_cut - out.returned_mm;
    out
}

// ---------------------------------------------------------------------------
// Settings and contacts
// ---------------------------------------------------------------------------

/// Imprint response of one terrain material.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImprintMaterial {
    /// Contact pressure in pascals the ground carries without a mark (`1..=1e9`). A body sinks
    /// only when its load over its footprint area is above this.
    pub firmness_pa: f32,
    /// Share of the displaced height laid evenly around a moving body (`0..=1`); the rest goes
    /// ahead of it. A body that does not slide lays all of it evenly.
    pub rim_share: f32,
    /// Deepest a body can press this material below its unpressed surface, in meters (`0..=10`).
    pub max_depth_m: f32,
}

impl ImprintMaterial {
    /// Built-in response of `material`.
    #[must_use]
    pub const fn preset(material: SandMaterial) -> Self {
        match material {
            SandMaterial::Sand => Self {
                firmness_pa: 1_500.0,
                rim_share: 0.6,
                max_depth_m: 0.12,
            },
            SandMaterial::Gravel => Self {
                firmness_pa: 8_000.0,
                rim_share: 0.5,
                max_depth_m: 0.05,
            },
            SandMaterial::Snow => Self {
                firmness_pa: 1_000.0,
                rim_share: 0.4,
                max_depth_m: 0.25,
            },
            SandMaterial::Soil => Self {
                firmness_pa: 20_000.0,
                rim_share: 0.5,
                max_depth_m: 0.04,
            },
        }
    }
}

/// An imprint setting outside its range. The agent protocol reports it as
/// `imprint_config_out_of_range`.
#[derive(Clone, Debug, Error, PartialEq)]
#[error("{field} must be in {range}, got {value}")]
pub struct ImprintConfigError {
    /// Name of the setting, as `terrain.imprint_config` spells it.
    pub field: String,
    /// The allowed range, as text.
    pub range: &'static str,
    /// The value that was refused.
    pub value: f64,
}

impl ImprintConfigError {
    /// Stable agent protocol code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        "imprint_config_out_of_range"
    }
}

/// Body imprint settings. Off by default.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct ImprintSettings {
    /// Whether contacts make imprints. `false` leaves the terrain and its journal untouched.
    pub enabled: bool,
    /// Response per material, indexed in [`SandMaterial::ALL`] order.
    pub materials: [ImprintMaterial; 4],
    /// Material of ground that has no material map and no layer material.
    pub default_material: SandMaterial,
    /// Speed at which a pressed body sinks to its depth, in meters per second (`0.001..=100`).
    pub sink_rate_m_per_s: f32,
    /// Width of the rim ring around a footprint in meters (`0.01..=64`).
    pub rim_width_m: f32,
    /// Slip speed at which the rim leans fully ahead of the body, in meters per second
    /// (`0.001..=100`).
    pub slip_full_speed_m_per_s: f32,
    /// Slump passes run on one awake window per fixed step (`1..=64`).
    pub relax_iterations_per_step: u32,
    /// Most window samples times passes relaxed per fixed step (`64..=16_777_216`). At least one
    /// window runs each step.
    pub relax_max_cells_per_step: u32,
    /// Fixed steps after which a window that is still awake announces its changed samples to
    /// collision and navigation (`0..=3600`; `0` announces only when the window settles).
    pub publish_awake_steps: u32,
}

impl Default for ImprintSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            materials: SandMaterial::ALL.map(ImprintMaterial::preset),
            default_material: SandMaterial::Sand,
            sink_rate_m_per_s: 0.25,
            rim_width_m: 0.5,
            slip_full_speed_m_per_s: 0.5,
            relax_iterations_per_step: 4,
            relax_max_cells_per_step: 65_536,
            publish_awake_steps: 30,
        }
    }
}

fn check_range(
    field: &str,
    value: f32,
    lo: f32,
    hi: f32,
    range: &'static str,
) -> Result<(), ImprintConfigError> {
    if value.is_finite() && value >= lo && value <= hi {
        Ok(())
    } else {
        Err(ImprintConfigError {
            field: field.to_owned(),
            range,
            value: f64::from(value),
        })
    }
}

impl ImprintSettings {
    /// Response of `material`.
    #[must_use]
    pub fn material(&self, material: SandMaterial) -> ImprintMaterial {
        self.materials[material_slot(material)]
    }

    /// Replaces the response of `material`.
    pub fn set_material(&mut self, material: SandMaterial, response: ImprintMaterial) {
        self.materials[material_slot(material)] = response;
    }

    /// Checks every value against its range.
    ///
    /// # Errors
    ///
    /// Returns the first setting that is not finite or lies outside its range.
    pub fn validate(&self) -> Result<(), ImprintConfigError> {
        for material in SandMaterial::ALL {
            let m = self.material(material);
            let id = material.id();
            check_range(
                &format!("materials.{id}.firmness_pa"),
                m.firmness_pa,
                1.0,
                1.0e9,
                "1..=1e9",
            )?;
            check_range(
                &format!("materials.{id}.rim_share"),
                m.rim_share,
                0.0,
                1.0,
                "0..=1",
            )?;
            check_range(
                &format!("materials.{id}.max_depth_m"),
                m.max_depth_m,
                0.0,
                10.0,
                "0..=10",
            )?;
        }
        check_range(
            "sink_rate_m_per_s",
            self.sink_rate_m_per_s,
            0.001,
            100.0,
            "0.001..=100",
        )?;
        check_range("rim_width_m", self.rim_width_m, 0.01, 64.0, "0.01..=64")?;
        check_range(
            "slip_full_speed_m_per_s",
            self.slip_full_speed_m_per_s,
            0.001,
            100.0,
            "0.001..=100",
        )?;
        let int_range = |field: &str, value: u32, lo: u32, hi: u32, range: &'static str| {
            if (lo..=hi).contains(&value) {
                Ok(())
            } else {
                Err(ImprintConfigError {
                    field: field.to_owned(),
                    range,
                    value: f64::from(value),
                })
            }
        };
        int_range(
            "relax_iterations_per_step",
            self.relax_iterations_per_step,
            1,
            MAX_SLUMP_ITERATIONS,
            "1..=64",
        )?;
        int_range(
            "relax_max_cells_per_step",
            self.relax_max_cells_per_step,
            64,
            16_777_216,
            "64..=16777216",
        )?;
        int_range(
            "publish_awake_steps",
            self.publish_awake_steps,
            0,
            3_600,
            "0..=3600",
        )
    }
}

fn material_slot(material: SandMaterial) -> usize {
    SandMaterial::ALL.iter().position(|m| *m == material).unwrap_or(0)
}

/// Outline of a contact footprint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImprintFootprint {
    /// A rectangle with [`ImprintContact::half_extents`] along [`ImprintContact::axis`] and across
    /// it.
    #[default]
    Box,
    /// A disc whose radius is the first value of [`ImprintContact::half_extents`].
    Disc,
}

impl ImprintFootprint {
    /// Lowercase name used by the agent protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Box => "box",
            Self::Disc => "disc",
        }
    }
}

/// One body resting on or sliding over the terrain during a fixed step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ImprintContact {
    /// Stable id of the body. Contacts are handled in ascending id order, one per body and step.
    pub body: u64,
    /// Footprint center in world XZ meters.
    pub center: [f32; 2],
    /// Footprint half sizes in meters (`> 0`); a disc reads the first value as its radius.
    pub half_extents: [f32; 2],
    /// World XZ direction of the footprint's first axis (any length; zero means world X).
    pub axis: [f32; 2],
    /// Footprint outline.
    pub footprint: ImprintFootprint,
    /// Force the body presses on the ground with, in newtons (`>= 0`).
    pub load_n: f32,
    /// Velocity of the body along the ground in world XZ meters per second.
    pub slip_velocity: [f32; 2],
}

impl ImprintContact {
    /// A box contact that does not slide, with its first axis along world X.
    #[must_use]
    pub const fn pressed_box(body: u64, center: [f32; 2], half_extents: [f32; 2], load_n: f32) -> Self {
        Self {
            body,
            center,
            half_extents,
            axis: [1.0, 0.0],
            footprint: ImprintFootprint::Box,
            load_n,
            slip_velocity: [0.0, 0.0],
        }
    }

    /// A disc contact that does not slide.
    #[must_use]
    pub const fn pressed_disc(body: u64, center: [f32; 2], radius_m: f32, load_n: f32) -> Self {
        Self {
            body,
            center,
            half_extents: [radius_m, radius_m],
            axis: [1.0, 0.0],
            footprint: ImprintFootprint::Disc,
            load_n,
            slip_velocity: [0.0, 0.0],
        }
    }

    /// The same contact sliding at `slip_velocity` (world XZ meters per second).
    #[must_use]
    pub const fn sliding(mut self, slip_velocity: [f32; 2]) -> Self {
        self.slip_velocity = slip_velocity;
        self
    }
}

/// Contacts gathered for the next [`step_terrain_imprint`]. The code that joins physics bodies
/// and the terrain collider fills it during the fixed step; the imprint step drains it.
#[derive(Resource, Clone, Debug, Default)]
pub struct ImprintContacts {
    contacts: Vec<ImprintContact>,
}

impl ImprintContacts {
    /// Adds one contact for the current fixed step.
    pub fn push(&mut self, contact: ImprintContact) {
        self.contacts.push(contact);
    }

    /// The contacts waiting for the imprint step.
    #[must_use]
    pub fn as_slice(&self) -> &[ImprintContact] {
        &self.contacts
    }

    /// Whether no contact is waiting.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.contacts.is_empty()
    }

    /// Drops every waiting contact.
    pub fn clear(&mut self) {
        self.contacts.clear();
    }
}

/// Why a contact made no imprint operation in a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImprintSkipReason {
    /// The contact pressure is at or below the firmness of the ground.
    LightLoad,
    /// The ground under the body is already at its depth and the body did not move.
    AtRest,
    /// No height sample lies under the footprint.
    OffTerrain,
    /// A value of the contact is not finite, a half size is not positive or the load is negative.
    BadContact,
    /// A second contact of a body in one step; only the first counts.
    DuplicateBody,
    /// The step already issued [`MAX_IMPRINT_OPS_PER_STEP`] operations.
    TooManyContacts,
    /// The deformation journal holds its maximum number of entries.
    JournalFull,
    /// Another deformation transaction was open during the step.
    TransactionOpen,
    /// [`ImprintSettings`] holds a value outside its range.
    BadSettings,
}

impl ImprintSkipReason {
    /// Every reason, in the order of [`ImprintRuntime::skip_counts`].
    pub const ALL: [Self; 9] = [
        Self::LightLoad,
        Self::AtRest,
        Self::OffTerrain,
        Self::BadContact,
        Self::DuplicateBody,
        Self::TooManyContacts,
        Self::JournalFull,
        Self::TransactionOpen,
        Self::BadSettings,
    ];

    /// Lowercase name used by the agent protocol.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LightLoad => "light_load",
            Self::AtRest => "at_rest",
            Self::OffTerrain => "off_terrain",
            Self::BadContact => "bad_contact",
            Self::DuplicateBody => "duplicate_body",
            Self::TooManyContacts => "too_many_contacts",
            Self::JournalFull => "journal_full",
            Self::TransactionOpen => "transaction_open",
            Self::BadSettings => "bad_settings",
        }
    }

    fn slot(self) -> usize {
        Self::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }
}

/// A contact that made no imprint operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImprintSkip {
    /// The body of the contact.
    pub body: u64,
    /// Why it was skipped.
    pub reason: ImprintSkipReason,
}

/// A window the slump is still relaxing after an imprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImprintWindow {
    /// Samples the next slump pass covers.
    pub rect: DirtyRect,
    /// Slump passes left before the window sleeps even if a sample still moves.
    pub passes_left: u32,
    /// Samples changed since the window last announced them (`None` when nothing is owed).
    pub unpublished: Option<DirtyRect>,
    /// Fixed steps since the window woke or last announced its samples.
    pub awake_steps: u32,
}

/// What one [`ImprintRuntime::step`] did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImprintStepReport {
    /// Imprint operations committed.
    pub imprint_ops: u32,
    /// Slump operations committed.
    pub slump_ops: u32,
    /// Journal sequence of the step's commit (`None` when the step wrote nothing).
    pub seq: Option<u64>,
    /// Samples the commit changed (`None` when it changed nothing).
    pub changed: Option<DirtyRect>,
    /// Lowest and highest height in meters the changed samples had before or after the commit.
    pub changed_height_range: Option<[f32; 2]>,
    /// Sample rectangles ready for collision and navigation: every window that settled this step
    /// and every awake window whose [`ImprintSettings::publish_awake_steps`] ran out.
    pub publish: Vec<DirtyRect>,
    /// Windows that went to sleep this step.
    pub windows_settled: u32,
    /// Volume the imprint operations moved from footprints to rims, in cubic millimeters.
    pub moved_volume_mm3: u128,
    /// Contacts that made no operation, in handling order.
    pub skipped: Vec<ImprintSkip>,
}

#[derive(Clone, Copy, Debug)]
struct Press {
    last_step: u64,
    /// Depth below the unpressed surface the press started at, in micrometers.
    base_um: i64,
    /// Depth reached so far, in micrometers.
    sunk_um: i64,
    /// Footprint center of the last operation.
    last_op_center_mm: Option<[i32; 2]>,
}

/// What [`ImprintRuntime::plan_contact`] reads about the ground and the step.
#[derive(Clone, Copy)]
struct Ground<'a> {
    settings: &'a ImprintSettings,
    deform: &'a TerrainDeformation,
    map: &'a TerrainMap,
    layers: Option<(&'a TerrainLayers, Option<&'a LayerWeightMap>)>,
    target: &'a DeformTargetMeta,
    step_us: u64,
}

#[derive(Clone, Copy, Debug)]
struct PlannedOp {
    body: u64,
    op: DeformOpMm,
    bounds: DirtyRect,
    press: Press,
}

/// Turns body contacts into journaled imprints and relaxes the rims they raise (ADR-16982).
///
/// The runtime holds no height: every change is a [`TerrainDeformation`] commit. Its own state
/// (how far each body has sunk, how much each sample has been pressed, which windows are awake)
/// only decides which operations the next step issues, so two runs fed the same contacts issue the
/// same operations.
#[derive(Resource, Clone, Debug, Default)]
pub struct ImprintRuntime {
    step_index: u64,
    presses: BTreeMap<u64, Press>,
    /// Net height change imprint operations gave each sample, in millimeters (cuts negative,
    /// rim positive). Samples at zero are not stored.
    net_mm: BTreeMap<u32, i32>,
    windows: Vec<ImprintWindow>,
    window_cursor: usize,
    last_seq: u64,
    last_baseline: u64,
    ops_total: u64,
    slump_ops_total: u64,
    windows_settled_total: u64,
    publishes_total: u64,
    moved_volume_mm3: u128,
    skip_counts: [u64; 9],
    last_skips: Vec<ImprintSkip>,
    last_step_cells: u32,
}

fn expand_rect(rect: DirtyRect, cells: u32, width: u32, height: u32) -> DirtyRect {
    DirtyRect {
        col_start: rect.col_start.saturating_sub(cells),
        col_end: rect.col_end.saturating_add(cells).min(width),
        row_start: rect.row_start.saturating_sub(cells),
        row_end: rect.row_end.saturating_add(cells).min(height),
    }
}

fn union(a: DirtyRect, b: DirtyRect) -> DirtyRect {
    if a.is_empty() {
        return b;
    }
    if b.is_empty() {
        return a;
    }
    DirtyRect {
        col_start: a.col_start.min(b.col_start),
        col_end: a.col_end.max(b.col_end),
        row_start: a.row_start.min(b.row_start),
        row_end: a.row_end.max(b.row_end),
    }
}

fn union_opt(a: Option<DirtyRect>, b: DirtyRect) -> Option<DirtyRect> {
    if b.is_empty() {
        return a;
    }
    Some(a.map_or(b, |a| union(a, b)))
}

fn overlaps(a: &DirtyRect, b: &DirtyRect) -> bool {
    a.col_start < b.col_end && b.col_start < a.col_end && a.row_start < b.row_end && b.row_start < a.row_end
}

fn rect_cells(rect: &DirtyRect) -> u32 {
    if rect.is_empty() {
        return 0;
    }
    (rect.col_end - rect.col_start).saturating_mul(rect.row_end - rect.row_start)
}

/// Center and radius in millimeters of the disc a slump operation needs to cover `rect`.
fn window_disc(target: &DeformTargetMeta, rect: &DirtyRect) -> ([i32; 2], i32) {
    let x0 = target.sample_x_mm(rect.col_start);
    let x1 = target.sample_x_mm(rect.col_end.max(1) - 1);
    let z0 = target.sample_z_mm(rect.row_start);
    let z1 = target.sample_z_mm(rect.row_end.max(1) - 1);
    let (sx, sz) = target.spacing_mm();
    let cell = i64::try_from(sx.max(sz).max(1)).unwrap_or(i64::MAX / 4);
    let radius = hypot_mm((x1 - x0 + 1) / 2, (z1 - z0 + 1) / 2).saturating_add(cell);
    let clamp = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    (
        [clamp((x0 + x1).div_euclid(2)), clamp((z0 + z1).div_euclid(2))],
        clamp(radius),
    )
}

impl ImprintRuntime {
    /// A runtime with no press, no pressed sample and no awake window.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Windows the slump is still relaxing.
    #[must_use]
    pub fn windows(&self) -> &[ImprintWindow] {
        &self.windows
    }

    /// Whether no window is awake.
    #[must_use]
    pub fn is_sleeping(&self) -> bool {
        self.windows.is_empty()
    }

    /// Bodies with a press in progress or recently ended.
    #[must_use]
    pub fn tracked_bodies(&self) -> usize {
        self.presses.len()
    }

    /// Depth in meters the press of `body` has reached below the unpressed surface, if it has one.
    #[must_use]
    pub fn sunk_depth_m(&self, body: u64) -> Option<f32> {
        self.presses.get(&body).map(|p| (p.sunk_um as f64 / 1.0e6) as f32)
    }

    /// Imprint operations committed since the runtime was made.
    #[must_use]
    pub const fn ops_total(&self) -> u64 {
        self.ops_total
    }

    /// Slump operations committed for imprint windows since the runtime was made.
    #[must_use]
    pub const fn slump_ops_total(&self) -> u64 {
        self.slump_ops_total
    }

    /// Windows that settled since the runtime was made.
    #[must_use]
    pub const fn windows_settled_total(&self) -> u64 {
        self.windows_settled_total
    }

    /// Sample rectangles handed to collision and navigation since the runtime was made.
    #[must_use]
    pub const fn publishes_total(&self) -> u64 {
        self.publishes_total
    }

    /// Volume moved from footprints to rims since the runtime was made, in cubic millimeters.
    #[must_use]
    pub const fn moved_volume_mm3(&self) -> u128 {
        self.moved_volume_mm3
    }

    /// The same volume in cubic meters.
    #[must_use]
    pub fn moved_volume_m3(&self) -> f64 {
        self.moved_volume_mm3 as f64 / 1.0e9
    }

    /// Skipped contacts per reason since the runtime was made, in [`ImprintSkipReason::ALL`] order.
    #[must_use]
    pub const fn skip_counts(&self) -> [u64; 9] {
        self.skip_counts
    }

    /// Contacts skipped in the most recent step that had contacts (at most
    /// [`MAX_IMPRINT_SKIPS_KEPT`]).
    #[must_use]
    pub fn last_skips(&self) -> &[ImprintSkip] {
        &self.last_skips
    }

    /// Window samples times passes relaxed in the most recent step.
    #[must_use]
    pub const fn last_step_cells(&self) -> u32 {
        self.last_step_cells
    }

    /// Samples with a net imprint change.
    #[must_use]
    pub fn pressed_samples(&self) -> usize {
        self.net_mm.len()
    }

    /// Forgets every press, pressed sample and window. The terrain is not touched.
    pub fn reset(&mut self) {
        self.presses.clear();
        self.net_mm.clear();
        self.windows.clear();
        self.window_cursor = 0;
    }

    fn skip(&mut self, report: &mut ImprintStepReport, body: u64, reason: ImprintSkipReason) {
        self.skip_counts[reason.slot()] = self.skip_counts[reason.slot()].saturating_add(1);
        report.skipped.push(ImprintSkip { body, reason });
    }

    /// Wakes a window over `rect`, joined with every awake window it overlaps.
    fn wake(&mut self, rect: DirtyRect, passes: u32) {
        if rect.is_empty() {
            return;
        }
        let mut merged = ImprintWindow {
            rect,
            passes_left: passes,
            unpublished: None,
            awake_steps: 0,
        };
        let mut slot = None;
        let mut i = 0;
        while i < self.windows.len() {
            if overlaps(&self.windows[i].rect, &merged.rect) {
                let old = self.windows.remove(i);
                merged.rect = union(merged.rect, old.rect);
                merged.passes_left = merged.passes_left.max(old.passes_left);
                merged.unpublished = match old.unpublished {
                    Some(r) => union_opt(merged.unpublished, r),
                    None => merged.unpublished,
                };
                merged.awake_steps = merged.awake_steps.max(old.awake_steps);
                if slot.is_none() {
                    slot = Some(i);
                }
                // The joined rectangle may now reach windows already passed.
                i = 0;
                continue;
            }
            i += 1;
        }
        let at = slot.unwrap_or(self.windows.len()).min(self.windows.len());
        self.windows.insert(at, merged);
    }

    /// Runs one fixed step: issues an imprint operation for each contact that presses the ground
    /// further, relaxes the awake windows, and commits both as one journal entry.
    ///
    /// `layers` and `paint` are read only when the controller has no material map and its material
    /// table is not the default, the same rule the slump follows. `step_us` is the length of the
    /// fixed step in microseconds.
    ///
    /// With [`ImprintSettings::enabled`] `false` the contacts are ignored; windows still awake
    /// from before keep relaxing until they sleep.
    #[tracing::instrument(skip_all, target = "regia_terrain")]
    pub fn step(
        &mut self,
        settings: &ImprintSettings,
        deform: &mut TerrainDeformation,
        map: &mut TerrainMap,
        layers: Option<(&TerrainLayers, Option<&LayerWeightMap>)>,
        contacts: &[ImprintContact],
        step_us: u32,
    ) -> ImprintStepReport {
        let mut report = ImprintStepReport::default();
        self.step_index = self.step_index.wrapping_add(1);
        self.last_step_cells = 0;
        let contacts = if settings.enabled { contacts } else { &[] };
        if contacts.is_empty() && self.windows.is_empty() {
            return report;
        }

        // A journal that went back (undo, restore, a loaded snapshot) took imprints with it: what
        // the runtime remembers about pressed samples no longer describes the terrain.
        if deform.journal_seq() < self.last_seq || deform.baseline_seq() != self.last_baseline {
            self.reset();
        }
        self.last_baseline = deform.baseline_seq();
        self.last_seq = deform.journal_seq();

        let mut order: Vec<usize> = (0..contacts.len()).collect();
        order.sort_by_key(|&i| {
            let c = &contacts[i];
            (
                c.body,
                c.center[0].to_bits(),
                c.center[1].to_bits(),
                c.load_n.to_bits(),
            )
        });

        if settings.validate().is_err() {
            for &i in &order {
                self.skip(&mut report, contacts[i].body, ImprintSkipReason::BadSettings);
            }
            self.keep_skips(&report);
            return report;
        }
        let blocked = if deform.open_tx().is_some() {
            Some(ImprintSkipReason::TransactionOpen)
        } else if deform.journal_len() >= MAX_JOURNAL_ENTRIES {
            Some(ImprintSkipReason::JournalFull)
        } else {
            None
        };
        if let Some(reason) = blocked {
            for &i in &order {
                self.skip(&mut report, contacts[i].body, reason);
            }
            self.keep_skips(&report);
            return report;
        }

        let target = DeformTargetMeta::of(map);
        let step_us = u64::from(step_us.max(1));
        let release_steps = RELEASE_US.div_ceil(step_us).max(1);
        let now = self.step_index;
        self.presses
            .retain(|_, p| now.wrapping_sub(p.last_step) <= release_steps);

        let slump = deform.slump_settings();
        let full_passes = slump.iterations.clamp(1, MAX_SLUMP_ITERATIONS);

        // Imprint operations, in contact order.
        let mut planned: Vec<PlannedOp> = Vec::new();
        let mut last_body = None;
        for &i in &order {
            let contact = &contacts[i];
            if last_body == Some(contact.body) {
                self.skip(&mut report, contact.body, ImprintSkipReason::DuplicateBody);
                continue;
            }
            last_body = Some(contact.body);
            if planned.len() >= MAX_IMPRINT_OPS_PER_STEP {
                self.skip(&mut report, contact.body, ImprintSkipReason::TooManyContacts);
                continue;
            }
            let ground = Ground {
                settings,
                deform,
                map,
                layers,
                target: &target,
                step_us,
            };
            match self.plan_contact(&ground, contact) {
                Ok(op) => planned.push(op),
                Err(reason) => {
                    // A body lying still keeps its press, so it does not start a second one.
                    if reason == ImprintSkipReason::AtRest
                        && let Some(press) = self.presses.get_mut(&contact.body)
                    {
                        press.last_step = now;
                    }
                    self.skip(&mut report, contact.body, reason);
                }
            }
        }
        if !contacts.is_empty() {
            self.keep_skips(&report);
        }

        for op in &planned {
            self.wake(
                expand_rect(op.bounds, WAKE_MARGIN_CELLS, target.width, target.height),
                full_passes,
            );
        }

        // Slump operations for the awake windows, within the step's sample budget.
        let law = sand_law_from_settings(&slump).ok();
        let rate_q16 = rate_to_q16(slump.rate).ok();
        let moisture_milli = moisture_to_milli(slump.moisture).ok();
        let mut slumped: Vec<usize> = Vec::new();
        let mut slump_ops: Vec<DeformOpMm> = Vec::new();
        if let (Some(law), Some(rate_q16), Some(moisture_milli)) = (law, rate_q16, moisture_milli) {
            let count = self.windows.len();
            let room = MAX_OPS_PER_TRANSACTION.saturating_sub(planned.len());
            let start = if count == 0 { 0 } else { self.window_cursor % count };
            let mut spent = 0u32;
            for n in 0..count {
                if slump_ops.len() >= room {
                    break;
                }
                let w = (start + n) % count;
                let window = &self.windows[w];
                let passes = settings.relax_iterations_per_step.min(window.passes_left).max(1);
                let cost = rect_cells(&window.rect).max(1).saturating_mul(passes);
                if !slump_ops.is_empty() && spent.saturating_add(cost) > settings.relax_max_cells_per_step {
                    self.window_cursor = w;
                    break;
                }
                spent = spent.saturating_add(cost);
                let (center_mm, radius_mm) = window_disc(&target, &window.rect);
                slump_ops.push(DeformOpMm::SandSlump {
                    center_mm,
                    radius_mm,
                    dry_q16: law.dry_q16,
                    wet_q16: law.wet_q16,
                    soaked_q16: law.soaked_q16,
                    moisture_milli,
                    wet_at_milli: law.wet_at_milli,
                    soaked_at_milli: law.soaked_at_milli,
                    iterations: passes,
                    rate_q16,
                });
                slumped.push(w);
            }
            self.last_step_cells = spent;
        } else {
            // The controller's slump settings cannot be turned into a law: nothing can relax.
            for window in &mut self.windows {
                window.passes_left = 0;
            }
        }

        if planned.is_empty() && slump_ops.is_empty() {
            self.retire_windows(&mut report, &[], settings);
            return report;
        }

        let Ok(tx) = deform.begin(DeformRegion::Full) else {
            for op in &planned {
                self.skip(&mut report, op.body, ImprintSkipReason::TransactionOpen);
            }
            self.keep_skips(&report);
            return report;
        };
        let queued = planned
            .iter()
            .map(|p| p.op)
            .chain(slump_ops.iter().copied())
            .try_for_each(|op| deform.submit_canonical(tx, op).map(|_| ()));
        let commit = match queued.and_then(|()| deform.commit_map_with_layers(tx, map, layers)) {
            Ok(commit) => commit,
            Err(err) => {
                tracing::warn!(target: "regia_terrain", "imprint step commit failed: {err}");
                let _ = deform.abort(tx);
                for op in &planned {
                    self.skip(&mut report, op.body, ImprintSkipReason::JournalFull);
                }
                self.keep_skips(&report);
                return report;
            }
        };
        self.last_seq = commit.seq;
        report.seq = Some(commit.seq);
        report.imprint_ops = planned.len() as u32;
        report.slump_ops = slump_ops.len() as u32;
        if !commit.dirty_rect.is_empty() {
            report.changed = Some(commit.dirty_rect);
            report.changed_height_range = Some([commit.world_min[1], commit.world_max[1]]);
        }
        self.ops_total = self.ops_total.saturating_add(planned.len() as u64);
        self.slump_ops_total = self.slump_ops_total.saturating_add(slump_ops.len() as u64);

        // Book the committed operations: presses, pressed samples, moved volume, window state.
        for op in &planned {
            self.presses.insert(op.body, op.press);
        }
        let (sx, sz) = target.spacing_mm();
        let cell_area_mm2 = (sx.max(1) * sz.max(1)) as u128;
        let mut raised_mm = 0u128;
        for &(idx, delta) in deform.last_imprint_deltas() {
            if delta > 0 {
                raised_mm += delta as u128;
            }
            let entry = self.net_mm.entry(idx).or_insert(0);
            *entry += delta;
            if *entry == 0 {
                self.net_mm.remove(&idx);
            }
        }
        report.moved_volume_mm3 = raised_mm * cell_area_mm2;
        self.moved_volume_mm3 = self.moved_volume_mm3.saturating_add(report.moved_volume_mm3);

        let op_dirty: Vec<Option<DirtyRect>> = deform.last_op_dirty().to_vec();
        for changed in op_dirty.iter().take(planned.len()).flatten() {
            if let Some(window) = self.windows.iter_mut().find(|w| overlaps(&w.rect, changed)) {
                window.unpublished = union_opt(window.unpublished, *changed);
            }
        }
        let mut quiet: Vec<usize> = Vec::new();
        for (n, &w) in slumped.iter().enumerate() {
            let passes = match slump_ops[n] {
                DeformOpMm::SandSlump { iterations, .. } => iterations,
                _ => 0,
            };
            let window = &mut self.windows[w];
            window.passes_left = window.passes_left.saturating_sub(passes);
            match op_dirty.get(planned.len() + n).copied().flatten() {
                Some(changed) => {
                    window.unpublished = union_opt(window.unpublished, changed);
                    // The window follows the samples that still move.
                    window.rect = expand_rect(changed, WAKE_MARGIN_CELLS, target.width, target.height);
                }
                None => quiet.push(w),
            }
        }
        self.retire_windows(&mut report, &quiet, settings);
        report
    }

    /// Puts to sleep the windows in `quiet` (their slump moved nothing) and the ones out of
    /// passes, and collects the rectangles owed to collision and navigation.
    fn retire_windows(
        &mut self,
        report: &mut ImprintStepReport,
        quiet: &[usize],
        settings: &ImprintSettings,
    ) {
        let mut kept = Vec::with_capacity(self.windows.len());
        for (w, mut window) in std::mem::take(&mut self.windows).into_iter().enumerate() {
            if quiet.contains(&w) || window.passes_left == 0 {
                if let Some(rect) = window.unpublished {
                    report.publish.push(rect);
                }
                report.windows_settled += 1;
                continue;
            }
            window.awake_steps = window.awake_steps.saturating_add(1);
            if settings.publish_awake_steps > 0
                && window.awake_steps >= settings.publish_awake_steps
                && let Some(rect) = window.unpublished.take()
            {
                report.publish.push(rect);
                window.awake_steps = 0;
            }
            kept.push(window);
        }
        self.windows = kept;
        if self.windows.is_empty() {
            self.window_cursor = 0;
        }
        self.windows_settled_total = self
            .windows_settled_total
            .saturating_add(u64::from(report.windows_settled));
        self.publishes_total = self.publishes_total.saturating_add(report.publish.len() as u64);
    }

    fn keep_skips(&mut self, report: &ImprintStepReport) {
        self.last_skips.clear();
        self.last_skips
            .extend(report.skipped.iter().take(MAX_IMPRINT_SKIPS_KEPT).copied());
    }

    /// Decides the operation for one contact, or why it makes none.
    fn plan_contact(
        &self,
        ground: &Ground<'_>,
        contact: &ImprintContact,
    ) -> Result<PlannedOp, ImprintSkipReason> {
        let Ground {
            settings,
            deform,
            map,
            layers,
            target,
            step_us,
        } = *ground;
        let finite = |v: [f32; 2]| v[0].is_finite() && v[1].is_finite();
        let disc = contact.footprint == ImprintFootprint::Disc;
        if !finite(contact.center)
            || !finite(contact.half_extents)
            || !finite(contact.axis)
            || !finite(contact.slip_velocity)
            || !contact.load_n.is_finite()
            || contact.load_n < 0.0
            || contact.half_extents[0] <= 0.0
            || (!disc && contact.half_extents[1] <= 0.0)
        {
            return Err(ImprintSkipReason::BadContact);
        }
        let (sx, sz) = target.spacing_mm();
        let sx = i64::try_from(sx.max(1)).unwrap_or(i64::MAX / 4);
        let sz = i64::try_from(sz.max(1)).unwrap_or(i64::MAX / 4);
        // A footprint narrower than the sample spacing would slip between samples: widen it until
        // it always holds one, and spread the load over the wider area.
        let limit = i64::from(MAX_IMPRINT_EXTENT_MM);
        let (hx, hz) = if disc {
            let r = i64::from(m_to_mm(contact.half_extents[0])).max((hypot_mm(sx, sz) + 1) / 2);
            (r.min(limit), r.min(limit))
        } else {
            let half = (sx.max(sz) + 1) / 2;
            // A turned box needs the diagonal of a cell to hold a sample.
            let axis = unit_q14(contact.axis, [IMPRINT_Q14, 0]);
            let floor = if axis[0] == 0 || axis[1] == 0 {
                half
            } else {
                (hypot_mm(sx, sz) + 1) / 2
            };
            (
                i64::from(m_to_mm(contact.half_extents[0])).max(floor).min(limit),
                i64::from(m_to_mm(contact.half_extents[1])).max(floor).min(limit),
            )
        };
        let center_mm = [m_to_mm(contact.center[0]), m_to_mm(contact.center[1])];
        let axis_q14 = unit_q14(contact.axis, [IMPRINT_Q14, 0]);
        let mut shape = ImprintShapeMm {
            center_mm,
            half_extents_mm: [hx as i32, hz as i32],
            axis_q14,
            disc,
            floor_mm: 0,
            floor_slope_q16: [0, 0],
            max_cut_mm: 0,
            rim_width_mm: m_to_mm(settings.rim_width_m).clamp(1, MAX_IMPRINT_EXTENT_MM),
            rim_share_q16: 0,
            push_q14: [0, 0],
        };

        // Samples under the footprint.
        let (cx, cz) = (i64::from(center_mm[0]), i64::from(center_mm[1]));
        let reach = shape.footprint_reach_mm() + 1;
        let under = target.rect_for_world_box_mm([cx - reach, cz - reach], [cx + reach, cz + reach]);
        let mut cells: Vec<(u32, i64, i64, i64, i64)> = Vec::new();
        for row in under.row_start..under.row_end {
            let z_mm = target.sample_z_mm(row);
            for col in under.col_start..under.col_end {
                let x_mm = target.sample_x_mm(col);
                if shape.distance_mm(x_mm, z_mm) != 0 {
                    continue;
                }
                let idx = row * target.width + col;
                let cur = i64::from(deform.sample_mm(map, idx));
                let net = i64::from(self.net_mm.get(&idx).copied().unwrap_or(0));
                cells.push((idx, x_mm - cx, z_mm - cz, cur, net));
            }
        }
        if cells.is_empty() {
            return Err(ImprintSkipReason::OffTerrain);
        }

        // Pressure against the firmness of the ground at the footprint center.
        let col = nearest_index(cx, target.sample_x_mm(0), sx, target.width);
        let row = nearest_index(cz, target.sample_z_mm(0), sz, target.height);
        let material = material_at(settings, deform, map, layers, col, row);
        let response = settings.material(material);
        let area_m2 = if disc {
            std::f64::consts::PI * (hx as f64 / 1000.0) * (hx as f64 / 1000.0)
        } else {
            4.0 * (hx as f64 / 1000.0) * (hz as f64 / 1000.0)
        };
        let pressure = f64::from(contact.load_n) / area_m2;
        let firmness = f64::from(response.firmness_pa);
        let max_depth_um = (f64::from(response.max_depth_m) * 1.0e6).round_ties_even() as i64;
        // The sinkage rises from zero at the firmness pressure toward the depth limit.
        let sinkage_um = if pressure > firmness {
            (max_depth_um as f64 * ((pressure - firmness) / pressure)).round_ties_even() as i64
        } else {
            0
        };
        if sinkage_um < 1_000 {
            return Err(ImprintSkipReason::LightLoad);
        }

        // Unpressed surface under the footprint: the heights without what imprints did to them,
        // as a least-squares plane so a body on a slope presses along the slope.
        let n = cells.len() as i128;
        let (mut sum_x, mut sum_z, mut sum_h, mut pressed_sum) = (0i128, 0i128, 0i128, 0i128);
        let mut pile_mm = 0i64;
        for &(_, dx, dz, cur, net) in &cells {
            sum_x += i128::from(dx);
            sum_z += i128::from(dz);
            sum_h += i128::from(cur - net);
            pressed_sum += i128::from((-net).max(0));
            pile_mm = pile_mm.max(net);
        }
        let (mean_x, mean_z, mean_h) = (sum_x.div_euclid(n), sum_z.div_euclid(n), sum_h.div_euclid(n));
        let (mut sxx, mut szz, mut sxz, mut sxh, mut szh) = (0i128, 0i128, 0i128, 0i128, 0i128);
        for &(_, dx, dz, cur, net) in &cells {
            // Centered on the whole-millimeter means, so the sums and their products stay inside
            // 128 bits for the largest footprint.
            let ux = i128::from(dx) - mean_x;
            let uz = i128::from(dz) - mean_z;
            let uh = i128::from(cur - net) - mean_h;
            sxx += ux * ux;
            szz += uz * uz;
            sxz += ux * uz;
            sxh += ux * uh;
            szh += uz * uh;
        }
        let det = sxx * szz - sxz * sxz;
        let max_slope = i128::from(MAX_IMPRINT_SLOPE_Q16);
        let q16 = i128::from(Q16);
        let (slope_x, slope_z) = if det > 0 {
            let gx = sxh * szz - szh * sxz;
            let gz = szh * sxx - sxh * sxz;
            (ratio_q16(gx, det), ratio_q16(gz, det))
        } else {
            (
                if sxx > 0 { sxh * q16 / sxx } else { 0 },
                if szz > 0 { szh * q16 / szz } else { 0 },
            )
        };
        let slope_x = slope_x.clamp(-max_slope, max_slope);
        let slope_z = slope_z.clamp(-max_slope, max_slope);
        // Plane height at the footprint center.
        let surface_mm = mean_h - (slope_x * sum_x + slope_z * sum_z).div_euclid(n * q16);

        // How far this press has sunk and how far it may.
        let pressed_um = (pressed_sum * 1000 / n) as i64;
        let previous = self.presses.get(&contact.body).copied();
        let mut press = previous.unwrap_or(Press {
            last_step: self.step_index,
            base_um: pressed_um.min(max_depth_um),
            sunk_um: pressed_um.min(max_depth_um),
            last_op_center_mm: None,
        });
        press.last_step = self.step_index;
        let goal_um = (press.base_um + sinkage_um).min(max_depth_um);
        let sinking = press.sunk_um < goal_um;
        if sinking {
            let rate_um_per_s = (f64::from(settings.sink_rate_m_per_s) * 1.0e6).round_ties_even() as i64;
            let step = ((i128::from(rate_um_per_s) * i128::from(step_us)) / 1_000_000).max(1) as i64;
            press.sunk_um = (press.sunk_um + step).min(goal_um);
        }
        let quarter_cell = (sx.min(sz) / 4).max(1);
        let moved = press.last_op_center_mm.is_none_or(|last| {
            (i64::from(last[0]) - cx).abs() >= quarter_cell || (i64::from(last[1]) - cz).abs() >= quarter_cell
        });

        let sunk_mm = press.sunk_um / 1000;
        shape.floor_mm =
            (surface_mm - i128::from(sunk_mm)).clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32;
        shape.floor_slope_q16 = [slope_x as i32, slope_z as i32];
        // One operation never cuts a sample deeper than the press depth plus what imprints piled
        // on the footprint, so a sample far above the floor plane is lowered step by step.
        shape.max_cut_mm = (sunk_mm + pile_mm.max(0)).clamp(0, i64::from(i32::MAX)) as i32;
        let above_floor = cells
            .iter()
            .any(|&(_, dx, dz, cur, _)| cur > shape.floor_at_mm(cx + dx, cz + dz));
        if sunk_mm == 0 || !above_floor || !(sinking || moved) {
            return Err(ImprintSkipReason::AtRest);
        }

        shape.rim_share_q16 =
            ((f64::from(response.rim_share) * Q16 as f64).round_ties_even() as u32).min(Q16 as u32);
        let full = f64::from(settings.slip_full_speed_m_per_s);
        shape.push_q14 = push_to_q14([
            (f64::from(contact.slip_velocity[0]) / full) as f32,
            (f64::from(contact.slip_velocity[1]) / full) as f32,
        ]);
        press.last_op_center_mm = Some(center_mm);

        let reach = shape.reach_mm();
        let bounds = target.rect_for_world_box_mm([cx - reach, cz - reach], [cx + reach, cz + reach]);
        Ok(PlannedOp {
            body: contact.body,
            op: DeformOpMm::Imprint {
                center_mm: shape.center_mm,
                half_extents_mm: shape.half_extents_mm,
                axis_q14: shape.axis_q14,
                disc: shape.disc,
                floor_mm: shape.floor_mm,
                floor_slope_q16: shape.floor_slope_q16,
                max_cut_mm: shape.max_cut_mm,
                rim_width_mm: shape.rim_width_mm,
                rim_share_q16: shape.rim_share_q16,
                push_q14: shape.push_q14,
            },
            bounds,
            press,
        })
    }
}

/// `num / den` in Q16, for `den > 0`.
fn ratio_q16(num: i128, den: i128) -> i128 {
    let q16 = i128::from(Q16);
    let whole = num.div_euclid(den);
    let rest = num.rem_euclid(den);
    // `rest < den`; shift the divisor down when the scaled remainder would not fit.
    let frac = if den < (i128::MAX >> 17) {
        rest * q16 / den
    } else {
        rest / (den >> 16).max(1)
    };
    whole.saturating_mul(q16).saturating_add(frac)
}

fn nearest_index(pos_mm: i64, origin_mm: i64, spacing_mm: i64, count: u32) -> u32 {
    let last = i64::from(count.max(1) - 1);
    (pos_mm - origin_mm + spacing_mm / 2)
        .div_euclid(spacing_mm.max(1))
        .clamp(0, last) as u32
}

/// Material of slump slot `slot`: the slots below four are the built-in materials and the slots
/// from five on are the terrain layers, classed by their names. Slot four (the controller's global
/// law) and a layer with no known material give `None`.
fn material_of_slot(slot: u8, layers: Option<&TerrainLayers>) -> Option<SandMaterial> {
    let slot = usize::from(slot);
    if let Some(material) = SandMaterial::ALL.get(slot) {
        return Some(*material);
    }
    let layer = layers?.layers.get(slot.checked_sub(5)?)?;
    SandMaterial::from_layer_name(&layer.name)
}

/// Material of the sample at `(col, row)`: the controller's material map, else the terrain layer's
/// material when the material table is customized, else the default of the settings.
fn material_at(
    settings: &ImprintSettings,
    deform: &TerrainDeformation,
    map: &TerrainMap,
    layers: Option<(&TerrainLayers, Option<&LayerWeightMap>)>,
    col: u32,
    row: u32,
) -> SandMaterial {
    let stack = layers.map(|(stack, _)| stack);
    if let Some(material_map) = deform
        .material_map()
        .filter(|m| m.matches_grid(map.width(), map.height()))
    {
        let idx = (row * map.width() + col) as usize;
        if let Some(material) = material_map
            .material_ids
            .get(idx)
            .and_then(|slot| material_of_slot(*slot, stack))
        {
            return material;
        }
    } else if !deform.material_table().is_default()
        && let Some((stack, paint)) = layers
    {
        let rect = DirtyRect {
            col_start: col,
            col_end: col + 1,
            row_start: row,
            row_end: row + 1,
        };
        if let Some(material) = sample_terrain_material_ids(map, stack, paint, rect)
            .first()
            .and_then(|slot| material_of_slot(*slot, Some(stack)))
        {
            return material;
        }
    }
    settings.default_material
}

// ---------------------------------------------------------------------------
// ECS
// ---------------------------------------------------------------------------

/// `FixedUpdate` ([`crate::TerrainPlugin`]): drains [`ImprintContacts`] into the
/// [`ImprintRuntime`] for the first `Terrain` (lowest entity id), keeps the terrain's bounds and
/// draw current with each step's commit, and writes one [`TerrainHeightsChanged`] per rectangle the
/// runtime hands to collision and navigation.
///
/// Costs one branch while imprints are off and no window is awake.
#[tracing::instrument(skip_all, target = "regia_terrain")]
pub fn step_terrain_imprint(
    (settings, mut runtime, mut contacts): (
        Res<ImprintSettings>,
        ResMut<ImprintRuntime>,
        ResMut<ImprintContacts>,
    ),
    deform: Option<ResMut<TerrainDeformation>>,
    fixed: Option<Res<FixedTime>>,
    patches: Option<Res<TerrainHeightPatches>>,
    mut terrains: Query<(
        Entity,
        &mut Terrain,
        Option<&TerrainPaint>,
        Option<&mut TerrainEdits>,
    )>,
    mut changed: MessageWriter<TerrainHeightsChanged>,
) {
    let idle = (!settings.enabled || contacts.is_empty()) && runtime.is_sleeping();
    if idle {
        if !contacts.is_empty() {
            contacts.clear();
        }
        return;
    }
    let waiting = std::mem::take(&mut contacts.contacts);
    let Some(mut deform) = deform else {
        return;
    };
    let Some(target_entity) = terrains.iter().map(|(e, ..)| e).min_by_key(|e| e.to_bits()) else {
        return;
    };
    let Ok((entity, mut terrain, paint, edits)) = terrains.get_mut(target_entity) else {
        return;
    };
    let step_us = fixed
        .map(|f| f.step().as_micros())
        .filter(|us| *us > 0)
        .map_or(16_667, |us| us.min(u128::from(u32::MAX)) as u32);

    let terrain = &mut *terrain;
    let report = runtime.step(
        &settings,
        &mut deform,
        &mut terrain.map,
        Some((&terrain.layers, paint.map(|p| &p.0))),
        &waiting,
        step_us,
    );
    if let Some(rect) = report.changed {
        terrain.minmax.update_region(&terrain.map, &rect);
        if let Some(patches) = patches.as_deref()
            && patches.draw_is_linked()
        {
            patches.send_to_draw(&terrain.map, rect);
        }
    }
    if report.publish.is_empty() {
        return;
    }
    let target = PatchTarget::of(&terrain.map);
    let draw_linked = patches
        .as_deref()
        .is_some_and(TerrainHeightPatches::draw_is_linked);
    let mut edits = edits;
    for rect in report.publish {
        if rect.is_empty() {
            continue;
        }
        if let Some(edits) = edits.as_mut() {
            let tiles = edit_cells_for_rect(&rect);
            edits.note(&terrain.map, &mut terrain.minmax, rect, &tiles);
            // A linked draw already took each step's samples; without one the edit upload draws
            // the window.
            if draw_linked {
                edits.take_draw_dirty();
            }
        }
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        for row in rect.row_start..rect.row_end {
            for col in rect.col_start..rect.col_end {
                let h = terrain
                    .map
                    .height_at_index((row * terrain.map.width() + col) as usize);
                lo = lo.min(h);
                hi = hi.max(h);
            }
        }
        // The window's samples moved by at most the press depth and the rim height; widen the box
        // by the deepest allowed press so it also covers where the surface was.
        let slack = settings
            .materials
            .iter()
            .fold(0.0f32, |acc, m| acc.max(m.max_depth_m));
        let ([x0, z0], [x1, z1]) = target.footprint(&rect);
        let generation = deform.generation();
        changed.write(TerrainHeightsChanged {
            entity: Some(entity),
            patch: generation,
            rect,
            world_min: [x0, lo - slack, z0],
            world_max: [x1, hi + slack, z1],
            generation,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(side: i64, spacing: i64, height: i32) -> Vec<ImprintCell> {
        let mut cells = Vec::new();
        for row in 0..side {
            for col in 0..side {
                cells.push(ImprintCell::new(
                    (row * side + col) as u32,
                    col * spacing,
                    row * spacing,
                    height,
                ));
            }
        }
        cells
    }

    fn shape(center: i32) -> ImprintShapeMm {
        ImprintShapeMm {
            center_mm: [center, center],
            half_extents_mm: [500, 500],
            axis_q14: [IMPRINT_Q14, 0],
            disc: false,
            floor_mm: -80,
            floor_slope_q16: [0, 0],
            max_cut_mm: 80,
            rim_width_mm: 500,
            rim_share_q16: 39_322,
            push_q14: [0, 0],
        }
    }

    fn sum(cells: &[ImprintCell]) -> i64 {
        cells.iter().map(|c| i64::from(c.delta_mm)).sum()
    }

    #[test]
    fn kernel_cut_equals_rim() {
        let mut cells = grid(17, 250, 0);
        let out = solve_imprint(&shape(2000), &mut cells, |_, candidate| candidate);
        assert_eq!(out.footprint_cells, 25);
        assert_eq!(out.moved_mm, 25 * 80);
        assert_eq!(out.returned_mm, 0);
        assert_eq!(sum(&cells), 0);
        assert!(cells.iter().any(|c| c.delta_mm > 0));
        assert!(cells.iter().filter(|c| c.delta_mm < 0).all(|c| c.delta_mm == -80));
    }

    #[test]
    fn kernel_is_symmetric_without_a_push() {
        let mut cells = grid(17, 250, 0);
        solve_imprint(&shape(2000), &mut cells, |_, candidate| candidate);
        // The rounding remainder goes out one millimeter at a time in index order, so mirrored
        // samples differ by at most that millimeter.
        for row in 0..17usize {
            for col in 0..17usize {
                let a = cells[row * 17 + col].delta_mm;
                let b = cells[(16 - row) * 17 + (16 - col)].delta_mm;
                assert!((a - b).abs() <= 1, "({col},{row}): {a} vs {b}");
            }
        }
    }

    #[test]
    fn kernel_push_leans_the_rim_ahead() {
        let mut cells = grid(17, 250, 0);
        let mut s = shape(2000);
        s.push_q14 = [IMPRINT_Q14, 0];
        solve_imprint(&s, &mut cells, |_, candidate| candidate);
        let ahead: i64 = cells
            .iter()
            .filter(|c| c.x_mm > 2500)
            .map(|c| i64::from(c.delta_mm.max(0)))
            .sum();
        let behind: i64 = cells
            .iter()
            .filter(|c| c.x_mm < 1500)
            .map(|c| i64::from(c.delta_mm.max(0)))
            .sum();
        let beside: i64 = cells
            .iter()
            .filter(|c| (1500..=2500).contains(&c.x_mm) && c.z_mm > 2500)
            .map(|c| i64::from(c.delta_mm.max(0)))
            .sum();
        assert!(ahead > 4 * behind.max(1), "ahead {ahead}, behind {behind}");
        assert!(beside > 0);
        assert_eq!(sum(&cells), 0);
    }

    #[test]
    fn kernel_passes_refused_shares_on() {
        let mut cells = grid(17, 250, 0);
        // Rim samples on the low-X side may not rise at all.
        let out = solve_imprint(&shape(2000), &mut cells, |cell, candidate| {
            if cell.x_mm < 1500 && candidate > cell.cur_mm {
                cell.cur_mm
            } else {
                candidate
            }
        });
        assert_eq!(out.returned_mm, 0);
        assert_eq!(out.moved_mm, 25 * 80);
        assert_eq!(sum(&cells), 0);
        assert!(cells.iter().filter(|c| c.x_mm < 1500).all(|c| c.delta_mm == 0));
    }

    #[test]
    fn kernel_puts_back_what_no_rim_takes() {
        let mut cells = grid(17, 250, 0);
        let out = solve_imprint(&shape(2000), &mut cells, |cell, candidate| {
            candidate.min(cell.cur_mm)
        });
        assert_eq!(out.moved_mm, 0);
        assert_eq!(out.returned_mm, 25 * 80);
        assert!(cells.iter().all(|c| c.delta_mm == 0));
    }

    #[test]
    fn kernel_keeps_volume_at_a_map_corner() {
        let mut cells = grid(17, 250, 0);
        let out = solve_imprint(&shape(0), &mut cells, |_, candidate| candidate);
        assert_eq!(out.footprint_cells, 9);
        assert_eq!(sum(&cells), 0);
        assert_eq!(out.moved_mm, 9 * 80);
    }

    #[test]
    fn kernel_floor_follows_the_slope() {
        let mut cells = grid(17, 250, 0);
        for cell in &mut cells {
            cell.cur_mm = (cell.x_mm / 10) as i32;
        }
        let mut s = shape(2000);
        s.floor_mm = 200 - 50;
        s.floor_slope_q16 = [6_554, 0];
        s.max_cut_mm = 60;
        solve_imprint(&s, &mut cells, |_, candidate| candidate);
        for cell in cells.iter().filter(|c| c.delta_mm < 0) {
            assert!((-51..=-49).contains(&cell.delta_mm), "cut {}", cell.delta_mm);
        }
        assert_eq!(sum(&cells), 0);
    }

    #[test]
    fn disc_and_turned_box_distances() {
        let mut s = shape(0);
        s.disc = true;
        assert_eq!(s.distance_mm(300, 400), 0);
        assert_eq!(s.distance_mm(600, 800), 500);
        s.disc = false;
        s.axis_q14 = unit_q14([1.0, 1.0], [IMPRINT_Q14, 0]);
        // The corner of the turned box lies on the world X axis at about 707 mm.
        assert_eq!(s.distance_mm(700, 0), 0);
        assert!(s.distance_mm(720, 0) >= 1);
        assert_eq!(s.distance_mm(500, 500), 207);
    }

    #[test]
    fn settings_ranges() {
        let mut s = ImprintSettings::default();
        assert!(!s.enabled);
        assert!(s.validate().is_ok());
        s.materials[0].rim_share = 1.5;
        let err = s.validate().expect_err("rim share above one");
        assert_eq!(err.code(), "imprint_config_out_of_range");
        assert_eq!(err.field, "materials.sand.rim_share");
        let s = ImprintSettings {
            sink_rate_m_per_s: f32::NAN,
            ..ImprintSettings::default()
        };
        assert!(s.validate().is_err());
        let s = ImprintSettings {
            relax_iterations_per_step: 0,
            ..ImprintSettings::default()
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn ratio_q16_matches_plain_division() {
        assert_eq!(ratio_q16(1, 2), 32_768);
        assert_eq!(ratio_q16(-1, 2), -32_768);
        assert_eq!(ratio_q16(3, 1), 3 * 65_536);
        let big = 1i128 << 120;
        assert_eq!(ratio_q16(big, big * 2), 32_768);
    }
}
