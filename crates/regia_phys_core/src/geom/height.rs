// SPDX-License-Identifier: MPL-2.0

//! Sampled height grids: bilinear or two-triangle heights, slopes and ray-march skipping
//! (spec 142 § 4.2).
//!
//! A [`HeightGrid`] holds `cols x rows` samples on a square lattice placed by a [`GridFrame`]. Row `iz`
//! sits at world `z = origin[1] + iz * spacing`; column `ix` at `x = origin[0] + ix * spacing`, or, with
//! [`GridFrame::mirror_x`], at `x = origin[0] + (cols - 1 - ix) * spacing` (sample column 0 at the far
//! `+x` edge, the order some terrain formats store). Points off the grid read the nearest edge.
//!
//! Two interpolations ([`HeightInterp`]):
//!
//! - **Bilinear** between the four samples around the point; its gradient is a central difference one
//!   sample apart, and [`HeightGrid::footprint_gradient`] is the slope of the uniform cubic B-spline
//!   through the 4 x 4 samples around the point, which has a continuous rate (a tilt that follows it
//!   does not change rate in steps at cell edges) and is exact on a plane.
//! - **Two triangles** per cell, split on a chosen diagonal of the lattice (piecewise-linear
//!   interpolation on a triangulated grid): the plane through the three samples of the triangle holding
//!   the point. Which diagonal ([`Diagonal`]), which triangle owns the points on it ([`DiagonalTie`]) and
//!   how the plane is evaluated ([`TriangleForm`]) are parameters, each with its exact operation order in
//!   its docs. The slope is the triangle's own; off the grid along an axis the surface is the edge line, so
//!   the slope along that axis is 0.
//! - **Custom**: a game's own height and slope functions ([`CustomInterp`]), for a surface no parameter
//!   above expresses. They read the grid through its public accessors and stay inside the Strict rules.
//!
//! Every height of the built-in interpolations is a weighted mean of the cell's samples, so it lies
//! between the lowest and highest of them (up to rounding). [`Peaks`] keeps the highest sample of each
//! square tile of cells (one level of a maximum mipmap); [`HeightGrid::peak_between`] takes the highest
//! tile the cells under a level segment fall in, plus a margin, and [`HeightGrid::above_run`] uses it to
//! let a ray march skip steps that are above all of them. The tile size, a widening of the covered cells
//! and the margin are a [`PeakBound`].

use std::collections::BTreeMap;

use crate::det_math::{DetMath, PortableTrig};
use crate::field::DisplacementField;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::TerrainHeight;
use crate::hash::{Mix, StateHash};
use crate::state::{self, DetReadLimits, DetReader, DetState, DetStateError, DetWriter, SnapshotKind};

/// Current [`DetState`] snapshot layout version for [`HeightGrid`] (ADR-15910).
///
/// Version 3 adds stable `u64` hook keys (and `within_cell` for [`CustomInterp`]) after custom
/// interpolation, edge-rule and patch-rule tags so custom hooks round-trip through a
/// [`HeightHookResolver`] and enter [`StateHash`]. A division scale, a non-default cell rule or a
/// non-default peak margin adds an extension block that a bit in the convention byte announces;
/// grids without them keep the same bytes (ADR-16752).
pub const HEIGHT_GRID_SNAPSHOT_VERSION: u32 = 3;

/// Oldest [`HeightGrid`] snapshot version accepted by [`HeightGrid::restore_with_hooks`] and
/// [`upgrade_height_grid_snapshot`]. Version 2 built-in grids migrate cleanly; version 2 frames
/// carrying unkeyed custom tags are refused with a clear `bad_value` error.
pub const MIN_HEIGHT_GRID_SNAPSHOT_VERSION: u32 = 2;

/// Derive a stable 64-bit FNV-1a key from a caller-chosen custom hook name (ADR-15910).
///
/// Matches [`crate::geom::model::fnv1a`] on `name.as_bytes()` and is usable in `const` items.
#[must_use]
pub const fn custom_hook_key(name: &str) -> u64 {
    let bytes = name.as_bytes();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        h ^= bytes[i] as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    h
}

/// Which height terms feed [`PeakBound::relative`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PeakMargin {
    /// Include the grid's lowest decoded sample:
    /// `(top + (|top| + |lowest|) * relative) + absolute`.
    #[default]
    TopAndLowest,
    /// Scale only the covered tiles' peak height:
    /// `(top + |top| * relative) + absolute`.
    TopOnly,
}

/// The parameters of the peak bound (module docs).
///
/// [`HeightGrid::peak_between`] over a segment whose clamped lattice coordinates run from `lo` to `hi` on
/// an axis takes the cells `floor(lo) - pad_cells ..= floor(hi) + pad_cells` on that axis (a coordinate on
/// the far edge in the last cell, the range limited to the grid), the tiles of `tile_cells` cells holding
/// them, and the highest of those tiles' maxima `top`. Under [`PeakMargin::TopAndLowest`] (the default)
/// it returns, in this order, with `f32` rounding at each step:
///
/// ```text
/// m = |top| + |lowest|        (lowest: the grid's lowest decoded sample)
/// m = m * relative
/// r = top + m
/// r = r + absolute
/// ```
///
/// Under [`PeakMargin::TopOnly`] it omits `|lowest|` and computes:
///
/// ```text
/// m = |top| * relative
/// r = top + m
/// r = r + absolute
/// ```
///
/// Under [`CellRule::TruncateWorld`] when a segment touches negative world coordinates, `top` is
/// the conservative extrapolated ceiling over `[-1, 1] × [-1, 1]` on the covered tiles, and the
/// combined margin `(m + absolute)` is multiplied by [`PeakBound::negative_side_scale`] (default
/// `1.0`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PeakBound {
    /// Cells per side of a peak tile (tile split size); 0 is taken as 1.
    pub tile_cells: usize,
    /// Cells added on each side of the segment's cell range before the tiles are read.
    pub pad_cells: usize,
    /// The margin's relative share (multiplies `|top| + |lowest|` under
    /// [`PeakMargin::TopAndLowest`] or `|top|` under [`PeakMargin::TopOnly`]).
    pub relative: f32,
    /// The margin's constant part, metres.
    pub absolute: f32,
    /// Which height terms feed [`PeakBound::relative`].
    pub margin: PeakMargin,
    /// Multiplier applied to the peak-bound margin on negative world coordinates under
    /// [`CellRule::TruncateWorld`] (default `1.0`).
    pub negative_side_scale: f32,
}

impl PeakBound {
    /// Regia's bound: 8 x 8-cell tiles, no padding, a margin of `1e-5` of `|top| + |lowest|` plus
    /// `1e-6` m (a few units in the last place of the samples, for the interpolation's rounding).
    pub const REGIA: PeakBound = PeakBound {
        tile_cells: 8,
        pad_cells: 0,
        relative: 1e-5,
        absolute: 1e-6,
        margin: PeakMargin::TopAndLowest,
        negative_side_scale: 1.0,
    };

    /// A bound with configurable `tile_cells` split size and [`PeakMargin::TopOnly`] margin
    /// `(top + |top| * relative) + absolute` (`negative_side_scale = 1.0`).
    #[must_use]
    pub const fn top_margin(tile_cells: usize, relative: f32, absolute: f32) -> Self {
        PeakBound {
            tile_cells,
            pad_cells: 0,
            relative,
            absolute,
            margin: PeakMargin::TopOnly,
            negative_side_scale: 1.0,
        }
    }

    /// Return a copy with peak tile split size set to `tile_cells` (0 is taken as 1).
    #[must_use]
    pub const fn with_tile_cells(mut self, tile_cells: usize) -> Self {
        self.tile_cells = tile_cells;
        self
    }

    /// Return a copy with cell padding set to `pad_cells`.
    #[must_use]
    pub const fn with_pad_cells(mut self, pad_cells: usize) -> Self {
        self.pad_cells = pad_cells;
        self
    }

    /// Return a copy with margin rule and coefficients updated.
    #[must_use]
    pub const fn with_margin(mut self, margin: PeakMargin, relative: f32, absolute: f32) -> Self {
        self.margin = margin;
        self.relative = relative;
        self.absolute = absolute;
        self
    }

    /// Return a copy with [`Self::negative_side_scale`] set to `scale`.
    #[must_use]
    pub const fn with_negative_side_scale(mut self, scale: f32) -> Self {
        self.negative_side_scale = scale;
        self
    }

    fn tile(&self) -> usize {
        self.tile_cells.max(1)
    }
}

impl Default for PeakBound {
    /// [`PeakBound::REGIA`].
    fn default() -> Self {
        PeakBound::REGIA
    }
}

/// `x` limited to `[lo, hi]` with two IEEE comparisons, std's own `f32::clamp` body: a `-0.0` or NaN
/// `x` inside the bounds comes back with its bits.
#[inline]
const fn clamp_keep_sign(x: f32, lo: f32, hi: f32) -> f32 {
    let mut r = x;
    if r < lo {
        r = lo;
    }
    if r > hi {
        r = hi;
    }
    r
}

/// How a grid's sample count relates to the extent it spans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GridConvention {
    /// `n` samples span `extent`, both edges sampled: `spacing = extent / (n - 1)`.
    #[default]
    SpanNMinus1,
    /// `n` samples span `extent` as `n` cells, the far edge unsampled: `spacing = extent / n` (formats
    /// that store a sample per cell and clamp the last one).
    SpanN,
}

impl GridConvention {
    /// The spacing of `samples` samples over `extent` metres under this convention; `0` for no samples
    /// (and for one sample under [`GridConvention::SpanNMinus1`]).
    #[must_use]
    pub fn spacing(self, extent: f32, samples: usize) -> f32 {
        let cells = match self {
            GridConvention::SpanNMinus1 => samples.saturating_sub(1),
            GridConvention::SpanN => samples,
        };
        if cells == 0 { 0.0 } else { extent / cells as f32 }
    }

    /// The extent `samples` samples `spacing` apart cover under this convention.
    #[must_use]
    pub fn extent(self, spacing: f32, samples: usize) -> f32 {
        let cells = match self {
            GridConvention::SpanNMinus1 => samples.saturating_sub(1),
            GridConvention::SpanN => samples,
        };
        spacing * cells as f32
    }
}

/// How a [`HeightGrid`] converts a raw stored sample into metres.
///
/// IEEE `f32` division `x / s` is not bit-identical to `x * (1.0 / s)` for non-powers-of-two, so
/// multiplication and division are distinct variants.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scale {
    /// Multiply each stored sample by the factor: `sample * factor`.
    Mul(f32),
    /// Divide each stored sample by the divisor: `sample / divisor`.
    Div(f32),
}

impl Scale {
    /// Neutral scale (`Scale::Mul(1.0)`): stored samples are metres bit for bit.
    pub const IDENTITY: Self = Self::Mul(1.0);

    /// Convert a raw stored sample into metres in strict `f32` order.
    #[inline]
    #[must_use]
    pub fn apply(self, raw: f32) -> f32 {
        match self {
            Self::Mul(s) => raw * s,
            Self::Div(s) => raw / s,
        }
    }

    /// Convert metres back into a raw stored sample using the inverse operation.
    #[inline]
    #[must_use]
    pub fn invert(self, height: f32) -> f32 {
        match self {
            Self::Mul(s) => height / s,
            Self::Div(s) => height * s,
        }
    }

    /// The underlying scalar parameter (`s` in `Mul(s)` or `Div(s)`).
    #[inline]
    #[must_use]
    pub const fn value(self) -> f32 {
        match self {
            Self::Mul(s) | Self::Div(s) => s,
        }
    }

    /// Whether the scale parameter is finite and non-zero.
    #[inline]
    #[must_use]
    pub fn is_usable(self) -> bool {
        let s = self.value();
        s.is_finite() && s != 0.0
    }

    /// Whether the scale parameter is finite and strictly positive.
    #[inline]
    #[must_use]
    pub fn is_positive(self) -> bool {
        let s = self.value();
        s.is_finite() && s > 0.0
    }
}

impl Default for Scale {
    /// [`Scale::IDENTITY`] (`Scale::Mul(1.0)`).
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl From<f32> for Scale {
    /// Wrap a multiplicative factor as [`Scale::Mul`].
    fn from(factor: f32) -> Self {
        Self::Mul(factor)
    }
}

/// Where a [`HeightGrid`] sits in the world and how its samples decode to metres.
///
/// `origin` places the grid's low corner directly: pass `[0.0, 0.0]` (or `[corner_x, corner_z]`)
/// for a corner-origin grid, or `[-extent_x * 0.5, -extent_z * 0.5]` for a centred grid.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridFrame {
    /// World `(x, z)` of the grid's low corner (sample row 0; column 0, or the last column when
    /// [`GridFrame::mirror_x`] is set).
    pub origin: [f32; 2],
    /// Metres between neighbouring samples on both axes. Must be finite and above 0.
    pub spacing: f32,
    /// Sample column 0 is at the grid's `+x` edge instead of its origin.
    pub mirror_x: bool,
    /// Conversion from raw sample units to metres: `sample * factor` under [`Scale::Mul`] or
    /// `sample / divisor` under [`Scale::Div`]. With [`Scale::IDENTITY`] (`Scale::Mul(1.0)`) the
    /// stored samples are the heights, bit for bit.
    pub height_scale: Scale,
    /// How [`GridFrame::from_extent`] turns an extent into a spacing (and [`HeightGrid::extent`] back).
    pub convention: GridConvention,
}

impl Default for GridFrame {
    /// A neutral corner-origin frame: origin at `[0.0, 0.0]`, 1 m spacing, no mirror, samples in
    /// metres ([`Scale::IDENTITY`]), [`GridConvention::SpanNMinus1`].
    fn default() -> Self {
        GridFrame {
            origin: [0.0, 0.0],
            spacing: 1.0,
            mirror_x: false,
            height_scale: Scale::IDENTITY,
            convention: GridConvention::SpanNMinus1,
        }
    }
}

impl GridFrame {
    /// A frame at `origin` whose `samples` samples per side span `extent` metres under `convention`.
    #[must_use]
    pub fn from_extent(origin: [f32; 2], extent: f32, samples: usize, convention: GridConvention) -> Self {
        GridFrame {
            origin,
            spacing: convention.spacing(extent, samples),
            convention,
            ..GridFrame::default()
        }
    }
}

/// How a [`HeightGrid`] interpolates between samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HeightInterp {
    /// Bilinear between the four samples around the point in weighted form:
    /// `a = h00 * (1 - tx) + h10 * tx`, `b = h01 * (1 - tx) + h11 * tx`, `a * (1 - tz) + b * tz`.
    #[default]
    Bilinear,
    /// Bilinear between the four samples in difference form:
    /// `top = h00 + (h10 - h00) * tx`, `bottom = h01 + (h11 - h01) * tx`,
    /// `top + (bottom - top) * tz`, with `det_clamp` on lattice bounds.
    BilinearDiff,
    /// Two planar triangles per cell.
    TwoTriangle {
        /// The diagonal each cell is split on.
        diagonal: Diagonal,
        /// Which triangle owns the points on the diagonal.
        tie: DiagonalTie,
        /// How the triangle's plane is evaluated.
        form: TriangleForm,
    },
    /// A game's own height and slope functions.
    Custom(CustomInterp),
}

impl HeightInterp {
    /// Two triangles per cell split on `diagonal`, the diagonal's points in the first triangle, barycentric
    /// weights.
    #[must_use]
    pub const fn two_triangle(diagonal: Diagonal) -> Self {
        HeightInterp::TwoTriangle {
            diagonal,
            tie: DiagonalTie::First,
            form: TriangleForm::Barycentric,
        }
    }
}

/// The diagonal a two-triangle cell is split on, in world axes: `ix` counts cells along world `+x` from the
/// grid's low-x edge (`(x - origin_x) / spacing`, mirrored or not) and `iz` along `+z`. Cell `(ix, iz)`
/// spans world-ordered columns `ix` to `ix + 1` and rows `iz` to `iz + 1`; `(u, v)` is the point's fraction
/// across it along world `x` and `z`. A mirror only changes which stored column a world-ordered column
/// reads (`cols - 1 - ix`), so a mirrored grid and the same ground stored unmirrored agree bit for bit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Diagonal {
    /// From sample `(ix, iz)` to `(ix + 1, iz + 1)`. The first triangle has corner `(ix + 1, iz)` and
    /// holds `v < u`; the second has corner `(ix, iz + 1)` and holds `v > u`.
    #[default]
    Rising,
    /// From sample `(ix + 1, iz)` to `(ix, iz + 1)`. The first triangle has corner `(ix, iz)` and holds
    /// `u + v < 1`; the second has corner `(ix + 1, iz + 1)` and holds `u + v > 1`. (`u + v` is one `f32`
    /// add.)
    Falling,
    /// [`Diagonal::Rising`] on cells with `ix + iz` even, [`Diagonal::Falling`] on odd ones.
    CheckerRising,
    /// [`Diagonal::Falling`] on cells with `ix + iz` even, [`Diagonal::Rising`] on odd ones.
    CheckerFalling,
}

impl Diagonal {
    /// The split cell `(ix, iz)` uses: `true` for rising.
    const fn rising(self, ix: usize, iz: usize) -> bool {
        let even = (ix + iz).is_multiple_of(2);
        match self {
            Diagonal::Rising => true,
            Diagonal::Falling => false,
            Diagonal::CheckerRising => even,
            Diagonal::CheckerFalling => !even,
        }
    }
}

/// Which triangle owns the points exactly on the diagonal ([`Diagonal`] names the first and second).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiagonalTie {
    /// The first triangle: rising `v <= u`, falling `u + v <= 1`.
    #[default]
    First,
    /// The second triangle: rising `v < u` is first, falling `u + v < 1` is first.
    Second,
}

/// How the plane of a two-triangle cell is evaluated. Both give the same plane; they round differently.
///
/// Each triangle has a corner off the diagonal (its right-angle corner `c` at cell fraction `(uc, vc)`)
/// and two slopes per lattice step, `du` along `u` and `dv` along `v`, each one `f32` subtraction of two
/// samples:
///
/// | triangle | `c` | `(uc, vc)` | `du` | `dv` |
/// |---|---|---|---|---|
/// | rising, first | `h10` | `(1, 0)` | `h10 - h00` | `h11 - h10` |
/// | rising, second | `h01` | `(0, 1)` | `h11 - h01` | `h01 - h00` |
/// | falling, first | `h00` | `(0, 0)` | `h10 - h00` | `h01 - h00` |
/// | falling, second | `h11` | `(1, 1)` | `h11 - h01` | `h11 - h10` |
///
/// (`hab` is world-ordered sample `(ix + a, iz + b)` in metres, see [`Diagonal`].) The slope a grid
/// reports is `du` and `dv` over the spacing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TriangleForm {
    /// The three samples' barycentric weights, summed left to right:
    ///
    /// ```text
    /// rising, first:   h00 * (1 - u) + h10 * (u - v) + h11 * v
    /// rising, second:  h00 * (1 - v) + h01 * (v - u) + h11 * u
    /// falling, first:  h00 * ((1 - u) - v) + h10 * u + h01 * v
    /// falling, second: h11 * ((u + v) - 1) + h10 * (1 - v) + h01 * (1 - u)
    /// ```
    #[default]
    Barycentric,
    /// The right-angle corner plus the slopes: `(c + du * (u - uc)) + dv * (v - vc)`, where a `- 0`
    /// is skipped (it changes no bit).
    Corner,
    /// Evaluate from the cell's `(0, 0)` sample `h00` using `(h00 + u * du) + v * dv` for both
    /// triangles of [`Diagonal::Rising`] and the first triangle of [`Diagonal::Falling`] (the
    /// second triangle of [`Diagonal::Falling`] does not contain `h00` and uses
    /// `(h11 + du * (u - 1)) + dv * (v - 1)`).
    Origin,
}

/// A game's own interpolation ([`HeightInterp::Custom`]): plain functions of the grid and world `(x, z)`,
/// which read it through [`HeightGrid::sample`], [`HeightGrid::lattice`] and the frame. They must follow
/// the Strict rules (`+ - * /`, comparisons, the `det_math` provider) to stay deterministic.
///
/// Carries a stable caller-chosen `key` folded into [`StateHash`] and written into snapshots so
/// [`HeightGrid::load_with_hooks`] and [`HeightGrid::restore_with_hooks`] can resolve it (ADR-15910).
#[derive(Clone, Copy)]
pub struct CustomInterp {
    /// Stable caller-chosen key identifying this custom interpolation in snapshots and state hashes.
    pub key: u64,
    /// The height at world `(x, z)`, metres.
    pub height: fn(&HeightGrid, f32, f32) -> f32,
    /// The slope `(d/dx, d/dz)` at world `(x, z)`.
    pub gradient: fn(&HeightGrid, f32, f32) -> [f32; 2],
    /// Every height `height` returns is at most the highest sample of the cell holding the point (the
    /// cell the built-in interpolations pick), so the peak tiles bound it. When `false`,
    /// [`HeightGrid::peak_between`] has no bound and no ray-march step is skipped.
    pub within_cell: bool,
}

impl CustomInterp {
    /// Construct a custom interpolation hook with an explicit `u64` key.
    #[must_use]
    pub const fn new(
        key: u64,
        height: fn(&HeightGrid, f32, f32) -> f32,
        gradient: fn(&HeightGrid, f32, f32) -> [f32; 2],
        within_cell: bool,
    ) -> Self {
        Self {
            key,
            height,
            gradient,
            within_cell,
        }
    }

    /// Construct a custom interpolation hook keyed by [`custom_hook_key`]`(name)`.
    #[must_use]
    pub const fn named(
        name: &str,
        height: fn(&HeightGrid, f32, f32) -> f32,
        gradient: fn(&HeightGrid, f32, f32) -> [f32; 2],
        within_cell: bool,
    ) -> Self {
        Self::new(custom_hook_key(name), height, gradient, within_cell)
    }
}

impl PartialEq for CustomInterp {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && core::ptr::fn_addr_eq(self.height, other.height)
            && core::ptr::fn_addr_eq(self.gradient, other.gradient)
            && self.within_cell == other.within_cell
    }
}

impl Eq for CustomInterp {}

impl core::hash::Hash for CustomInterp {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        (self.height as *const ()).hash(state);
        (self.gradient as *const ()).hash(state);
        self.within_cell.hash(state);
    }
}

impl core::fmt::Debug for CustomInterp {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CustomInterp")
            .field("key", &self.key)
            .field("height", &(self.height as *const ()))
            .field("gradient", &(self.gradient as *const ()))
            .field("within_cell", &self.within_cell)
            .finish()
    }
}

/// Cell mask value for a solid height-grid cell.
pub const CELL_SOLID: u8 = 0;
/// Cell mask value for an open terrain hole (mouth cut or cave opening).
pub const CELL_HOLE: u8 = 1;
/// Cell mask value for an open vertical shaft (skylight collapse).
pub const CELL_SHAFT: u8 = 2;

/// Default sentinel height marking an unset sample inside a [`HeightPatch`].
pub const UNSET_PATCH_HEIGHT: f32 = -1.0e9;

/// Default ragged-edge nearest-corner squared-distance threshold (in cell units) for [`HeightPatch`].
pub const DEFAULT_PATCH_EDGE_RADIUS_SQ: f32 = 0.25;

/// Caller-supplied coordinate mapping hook for [`EdgeRule::Custom`].
///
/// Receives `(unclamped_lattice_coord, max_sample_index)` and returns `Some(mapped)` in
/// `[0.0, max_sample_index]` or `None` when out of bounds. Must follow Strict arithmetic rules.
/// Carries a stable caller-chosen `key` folded into [`StateHash`] and written into snapshots so
/// [`HeightGrid::load_with_hooks`] and [`HeightGrid::restore_with_hooks`] can resolve it (ADR-15910).
#[derive(Clone, Copy)]
pub struct EdgeRuleFn {
    /// Stable caller-chosen key identifying this boundary mapping rule in snapshots and state hashes.
    pub key: u64,
    /// Coordinate mapping function `(unclamped_lattice_coord, max_sample_index) -> Option<mapped>`.
    pub map: fn(f32, usize) -> Option<f32>,
}

impl EdgeRuleFn {
    /// Construct a custom edge-rule hook with an explicit `u64` key.
    #[must_use]
    pub const fn new(key: u64, map: fn(f32, usize) -> Option<f32>) -> Self {
        Self { key, map }
    }

    /// Construct a custom edge-rule hook keyed by [`custom_hook_key`]`(name)`.
    #[must_use]
    pub const fn named(name: &str, map: fn(f32, usize) -> Option<f32>) -> Self {
        Self::new(custom_hook_key(name), map)
    }
}

impl PartialEq for EdgeRuleFn {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && core::ptr::fn_addr_eq(self.map, other.map)
    }
}

impl Eq for EdgeRuleFn {}

impl core::hash::Hash for EdgeRuleFn {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        (self.map as *const ()).hash(state);
    }
}

impl core::fmt::Debug for EdgeRuleFn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EdgeRuleFn")
            .field("key", &self.key)
            .field("map", &(self.map as *const ()))
            .finish()
    }
}

/// How a [`HeightGrid`] selects the cell index `(ix, iz)` for a world coordinate `(x, z)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CellRule {
    /// Floor the lattice coordinate toward negative infinity:
    /// `floor((coord - origin) / spacing)`.
    #[default]
    Floor,
    /// Truncate the world coordinate in cell units toward zero:
    /// `trunc(coord / spacing) - trunc(origin / spacing)`, clamped to `0..=cells - 1`, with
    /// signed local offset `k - index`. Differs from [`CellRule::Floor`] on negative world
    /// coordinates that are not exact multiples of `spacing`.
    TruncateWorld,
}

/// How a [`HeightGrid`] handles world coordinates past the grid's border samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum EdgeRule {
    /// Clamp to the nearest edge sample (flat past the edge).
    #[default]
    Clamp,
    /// Report no ground (`None`) outside `[0, max]` on fallible queries (`TerrainHeight`,
    /// [`HeightGrid::sample_checked`]); infallible queries clamp.
    NoneOutside,
    /// Periodically wrap coordinates into `[0, max)` via `rem_euclid`.
    Wrap,
    /// Extend the nearest edge cell's triangle plane linearly past the map border instead of
    /// clamping to a flat edge; corners past the map read the edge sample.
    Extrapolate,
    /// A game's own boundary mapping function.
    Custom(EdgeRuleFn),
}

impl EdgeRule {
    /// Map unclamped lattice coordinate `k` onto `[0.0, max]` or `None` if outside.
    #[inline]
    fn map(self, k: f32, max: usize) -> Option<f32> {
        let max_f = max as f32;
        match self {
            EdgeRule::Clamp | EdgeRule::Extrapolate => Some(clamp_keep_sign(k, 0.0, max_f)),
            EdgeRule::NoneOutside => {
                if k.is_finite() && k >= 0.0 && k <= max_f {
                    Some(k)
                } else {
                    None
                }
            }
            EdgeRule::Wrap => {
                if !k.is_finite() || max == 0 {
                    return None;
                }
                let wrapped = k.rem_euclid(max_f);
                Some(clamp_keep_sign(wrapped, 0.0, max_f))
            }
            EdgeRule::Custom(f) => (f.map)(k, max).map(|v| clamp_keep_sign(v, 0.0, max_f)),
        }
    }

    #[inline]
    fn is_clamp(self) -> bool {
        matches!(self, EdgeRule::Clamp)
    }

    #[inline]
    fn is_extrapolate(self) -> bool {
        matches!(self, EdgeRule::Extrapolate)
    }
}

/// Caller-supplied patch combination hook for [`PatchRule::Custom`].
///
/// Receives `(grid_height, patch_height)` and returns the combined height in metres. Must follow
/// Strict arithmetic rules. Carries a stable caller-chosen `key` folded into [`StateHash`] and
/// written into snapshots so [`HeightGrid::load_with_hooks`] and [`HeightGrid::restore_with_hooks`]
/// can resolve it (ADR-15910).
#[derive(Clone, Copy)]
pub struct PatchCombineFn {
    /// Stable caller-chosen key identifying this patch combination rule in snapshots and state hashes.
    pub key: u64,
    /// Patch combination function `(grid_height, patch_height) -> combined_height`.
    pub combine: fn(f32, f32) -> f32,
}

impl PatchCombineFn {
    /// Construct a custom patch-combination hook with an explicit `u64` key.
    #[must_use]
    pub const fn new(key: u64, combine: fn(f32, f32) -> f32) -> Self {
        Self { key, combine }
    }

    /// Construct a custom patch-combination hook keyed by [`custom_hook_key`]`(name)`.
    #[must_use]
    pub const fn named(name: &str, combine: fn(f32, f32) -> f32) -> Self {
        Self::new(custom_hook_key(name), combine)
    }
}

impl PartialEq for PatchCombineFn {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && core::ptr::fn_addr_eq(self.combine, other.combine)
    }
}

impl Eq for PatchCombineFn {}

impl core::hash::Hash for PatchCombineFn {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.key.hash(state);
        (self.combine as *const ()).hash(state);
    }
}

impl core::fmt::Debug for PatchCombineFn {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PatchCombineFn")
            .field("key", &self.key)
            .field("combine", &(self.combine as *const ()))
            .finish()
    }
}

/// Resolves caller-defined [`HeightGrid`] custom hooks by stable `u64` key during snapshot load
/// (ADR-15910).
///
/// Use [`HeightGridHooks`] for an in-memory registry, or implement this trait directly on a
/// static match table when zero allocation is preferred.
pub trait HeightHookResolver {
    /// Look up a [`CustomInterp`] by its stable `key`.
    fn interp(&self, key: u64) -> Option<CustomInterp> {
        let _ = key;
        None
    }

    /// Look up an [`EdgeRuleFn`] by its stable `key`.
    fn edge_rule(&self, key: u64) -> Option<EdgeRuleFn> {
        let _ = key;
        None
    }

    /// Look up a [`PatchCombineFn`] by its stable `key`.
    fn patch_rule(&self, key: u64) -> Option<PatchCombineFn> {
        let _ = key;
        None
    }
}

impl<R: HeightHookResolver + ?Sized> HeightHookResolver for &R {
    fn interp(&self, key: u64) -> Option<CustomInterp> {
        (**self).interp(key)
    }

    fn edge_rule(&self, key: u64) -> Option<EdgeRuleFn> {
        (**self).edge_rule(key)
    }

    fn patch_rule(&self, key: u64) -> Option<PatchCombineFn> {
        (**self).patch_rule(key)
    }
}

/// Deterministic registry of caller-defined [`HeightGrid`] custom hooks, keyed by `u64` (ADR-15910).
///
/// Register each [`CustomInterp`], [`EdgeRuleFn`] and [`PatchCombineFn`] that snapshots may
/// reference, then pass the registry to [`HeightGrid::load_with_hooks`] or
/// [`HeightGrid::restore_with_hooks`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeightGridHooks {
    interps: BTreeMap<u64, CustomInterp>,
    edge_rules: BTreeMap<u64, EdgeRuleFn>,
    patch_rules: BTreeMap<u64, PatchCombineFn>,
}

impl HeightGridHooks {
    /// Create an empty custom-hook registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register `hook` under `hook.key`, returning any previous entry for that key.
    pub fn register_interp(&mut self, hook: CustomInterp) -> Option<CustomInterp> {
        self.interps.insert(hook.key, hook)
    }

    /// Register `hook` under `hook.key`, returning any previous entry for that key.
    pub fn register_edge_rule(&mut self, hook: EdgeRuleFn) -> Option<EdgeRuleFn> {
        self.edge_rules.insert(hook.key, hook)
    }

    /// Register `hook` under `hook.key`, returning any previous entry for that key.
    pub fn register_patch_rule(&mut self, hook: PatchCombineFn) -> Option<PatchCombineFn> {
        self.patch_rules.insert(hook.key, hook)
    }

    /// Builder-style registration for a [`CustomInterp`].
    #[must_use]
    pub fn with_interp(mut self, hook: CustomInterp) -> Self {
        self.register_interp(hook);
        self
    }

    /// Builder-style registration for an [`EdgeRuleFn`].
    #[must_use]
    pub fn with_edge_rule(mut self, hook: EdgeRuleFn) -> Self {
        self.register_edge_rule(hook);
        self
    }

    /// Builder-style registration for a [`PatchCombineFn`].
    #[must_use]
    pub fn with_patch_rule(mut self, hook: PatchCombineFn) -> Self {
        self.register_patch_rule(hook);
        self
    }

    /// Look up a registered [`CustomInterp`] by `key`.
    #[must_use]
    pub fn interp(&self, key: u64) -> Option<CustomInterp> {
        self.interps.get(&key).copied()
    }

    /// Look up a registered [`EdgeRuleFn`] by `key`.
    #[must_use]
    pub fn edge_rule(&self, key: u64) -> Option<EdgeRuleFn> {
        self.edge_rules.get(&key).copied()
    }

    /// Look up a registered [`PatchCombineFn`] by `key`.
    #[must_use]
    pub fn patch_rule(&self, key: u64) -> Option<PatchCombineFn> {
        self.patch_rules.get(&key).copied()
    }

    /// True when no custom hook is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.interps.is_empty() && self.edge_rules.is_empty() && self.patch_rules.is_empty()
    }
}

impl HeightHookResolver for HeightGridHooks {
    fn interp(&self, key: u64) -> Option<CustomInterp> {
        HeightGridHooks::interp(self, key)
    }

    fn edge_rule(&self, key: u64) -> Option<EdgeRuleFn> {
        HeightGridHooks::edge_rule(self, key)
    }

    fn patch_rule(&self, key: u64) -> Option<PatchCombineFn> {
        HeightGridHooks::patch_rule(self, key)
    }
}

/// Empty resolver used by keyless `DetState::load` paths.
pub(crate) struct NoHeightHooks;

impl HeightHookResolver for NoHeightHooks {}

/// How a [`HeightPatch`] combines with the underlying [`HeightGrid`] height.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PatchRule {
    /// Take `det_min(patch_height, grid_height)`: a patch under a passage mouth lowers the ground
    /// without raising surrounding terrain.
    #[default]
    MinWithGrid,
    /// Take `det_max(patch_height, grid_height)`.
    MaxWithGrid,
    /// Replace the grid height with the patch height wherever the patch answers.
    Replace,
    /// Add the patch height as a delta to the grid height (`grid_height + patch_height`).
    Add,
    /// A game's own combination function `(grid_height, patch_height) -> height`.
    Custom(PatchCombineFn),
}

impl PatchRule {
    /// Combine `grid_height` with `patch_height` under this rule.
    #[inline]
    #[must_use]
    pub fn combine(self, grid_height: f32, patch_height: f32) -> f32 {
        match self {
            PatchRule::MinWithGrid => det_min(patch_height, grid_height),
            PatchRule::MaxWithGrid => det_max(patch_height, grid_height),
            PatchRule::Replace => patch_height,
            PatchRule::Add => grid_height + patch_height,
            PatchRule::Custom(f) => (f.combine)(grid_height, patch_height),
        }
    }
}

/// A rectangular local height patch laid over a [`HeightGrid`] (for example, a passage-mouth
/// funnel or a skylight collapse shaft).
///
/// Cell `(c, r)` sits at `origin + (c, r) * spacing`. Samples at or below `unset_sentinel + 1.0`
/// (or non-finite) are treated as unset. Inside a cell where all four corners are set, height is
/// bilinear in difference form:
///
/// ```text
/// top    = h00 + (h10 - h00) * tx
/// bottom = h01 + (h11 - h01) * tx
/// height = top + (bottom - top) * tz
/// ```
///
/// On a ragged edge (at least one corner unset), the nearest set corner within squared cell
/// distance `edge_radius_sq` answers; otherwise [`HeightPatch::sample`] returns `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct HeightPatch {
    /// World `(x, z)` of sample `(0, 0)`.
    pub origin: [f32; 2],
    /// Cell spacing in metres (must be finite and `> 0`).
    pub spacing: f32,
    /// Samples per row (`>= 2`).
    pub cols: usize,
    /// Rows (`>= 2`).
    pub rows: usize,
    /// Row-major height samples (`cols * rows` entries).
    pub samples: Vec<f32>,
    /// Values `<= unset_sentinel + 1.0` or non-finite are treated as unset.
    pub unset_sentinel: f32,
    /// Squared cell-unit radius for nearest-set-corner fallback on ragged patch edges.
    pub edge_radius_sq: f32,
    /// Whether this patch marks an open vertical shaft (skylight collapse).
    pub is_shaft: bool,
}

/// Borrowed view of a rectangular patch grid for zero-allocation sampling ([`sample_patch_slice`]).
#[derive(Clone, Copy, Debug)]
pub struct HeightPatchView<'a> {
    /// World `(x, z)` of sample `(0, 0)`.
    pub origin: [f32; 2],
    /// Cell spacing in metres (must be finite and `> 0`).
    pub spacing: f32,
    /// Samples per row (`>= 2`).
    pub cols: usize,
    /// Rows (`>= 2`).
    pub rows: usize,
    /// Row-major height samples (`cols * rows` entries).
    pub samples: &'a [f32],
    /// Values `<= unset_sentinel + 1.0` or non-finite are treated as unset.
    pub unset_sentinel: f32,
    /// Squared cell-unit radius for nearest-set-corner fallback on ragged patch edges.
    pub edge_radius_sq: f32,
}

/// Zero-allocation patch sampler over a borrowed [`HeightPatchView`].
///
/// Shares the exact operation order of [`HeightPatch::sample`]: difference-form bilinear
/// interpolation when all four cell corners are set (`> unset_sentinel + 1.0` and finite), or the
/// nearest set corner within squared cell distance `edge_radius_sq` on a ragged edge.
#[must_use]
pub fn sample_patch_slice(view: &HeightPatchView<'_>, x: f32, z: f32) -> Option<f32> {
    if view.cols < 2
        || view.rows < 2
        || !(view.spacing.is_finite() && view.spacing > 0.0)
        || view.samples.len() != view.cols.saturating_mul(view.rows)
    {
        return None;
    }
    let fx = (x - view.origin[0]) / view.spacing;
    let fz = (z - view.origin[1]) / view.spacing;
    let max_x = (view.cols - 1) as f32;
    let max_z = (view.rows - 1) as f32;
    if !(0.0..=max_x).contains(&fx) || !(0.0..=max_z).contains(&fz) {
        return None;
    }
    let c0 = (fx.floor() as usize).min(view.cols - 2);
    let r0 = (fz.floor() as usize).min(view.rows - 2);
    let tx = fx - c0 as f32;
    let tz = fz - r0 as f32;
    let cell = |c: usize, r: usize| -> Option<f32> {
        let h = *view.samples.get(r * view.cols + c)?;
        (h > view.unset_sentinel + 1.0 && h.is_finite()).then_some(h)
    };
    let corners = [
        cell(c0, r0),
        cell(c0 + 1, r0),
        cell(c0, r0 + 1),
        cell(c0 + 1, r0 + 1),
    ];
    if let [Some(h00), Some(h10), Some(h01), Some(h11)] = corners {
        let top = h00 + (h10 - h00) * tx;
        let bottom = h01 + (h11 - h01) * tx;
        return Some(top + (bottom - top) * tz);
    }
    let nearest = [
        (c0, r0, tx, tz),
        (c0 + 1, r0, 1.0 - tx, tz),
        (c0, r0 + 1, tx, 1.0 - tz),
        (c0 + 1, r0 + 1, 1.0 - tx, 1.0 - tz),
    ];
    let mut best: Option<(f32, f32)> = None;
    for (c, r, dx, dz) in nearest {
        if let Some(h) = cell(c, r) {
            let d = dx * dx + dz * dz;
            if best.is_none_or(|(bd, _)| d < bd) {
                best = Some((d, h));
            }
        }
    }
    best.filter(|(d, _)| *d <= view.edge_radius_sq).map(|(_, h)| h)
}

/// Zero-allocation difference-form bilinear sampler matching [`HeightInterp::BilinearDiff`] with
/// [`EdgeRule::Clamp`].
///
/// Exact operation order:
/// ```text
/// fx = det_clamp((x - origin[0]) / spacing, 0, cols - 1)
/// fz = det_clamp((z - origin[1]) / spacing, 0, rows - 1)
/// ix = floor(fx) as usize, iz = floor(fz) as usize
/// tx = fx - ix, tz = fz - iz
/// top    = h00 + (h10 - h00) * tx
/// bottom = h01 + (h11 - h01) * tx
/// out    = top + (bottom - top) * tz
/// ```
#[must_use]
pub fn sample_bilinear_diff_clamped(
    origin: [f32; 2],
    spacing: f32,
    cols: usize,
    rows: usize,
    x: f32,
    z: f32,
    sample_at: impl Fn(usize, usize) -> f32,
) -> f32 {
    let max_x = cols - 1;
    let max_z = rows - 1;
    let fx = det_clamp((x - origin[0]) / spacing, 0.0, max_x as f32);
    let fz = det_clamp((z - origin[1]) / spacing, 0.0, max_z as f32);
    let ix = fx.floor() as usize;
    let iz = fz.floor() as usize;
    let ix1 = (ix + 1).min(max_x);
    let iz1 = (iz + 1).min(max_z);
    let tx = fx - ix as f32;
    let tz = fz - iz as f32;
    let h00 = sample_at(ix, iz);
    let h10 = sample_at(ix1, iz);
    let h01 = sample_at(ix, iz1);
    let h11 = sample_at(ix1, iz1);
    let top = h00 + (h10 - h00) * tx;
    let bottom = h01 + (h11 - h01) * tx;
    top + (bottom - top) * tz
}

impl HeightPatch {
    /// Create a patch with default [`UNSET_PATCH_HEIGHT`] sentinel and
    /// [`DEFAULT_PATCH_EDGE_RADIUS_SQ`] edge fallback.
    #[must_use]
    pub fn new(
        origin: [f32; 2],
        spacing: f32,
        cols: usize,
        rows: usize,
        samples: Vec<f32>,
        is_shaft: bool,
    ) -> Self {
        Self {
            origin,
            spacing,
            cols,
            rows,
            samples,
            unset_sentinel: UNSET_PATCH_HEIGHT,
            edge_radius_sq: DEFAULT_PATCH_EDGE_RADIUS_SQ,
            is_shaft,
        }
    }

    /// Sample the patch at world `(x, z)`, returning `None` outside its rectangle or over unset
    /// cells past `edge_radius_sq`.
    #[must_use]
    pub fn sample(&self, x: f32, z: f32) -> Option<f32> {
        sample_patch_slice(
            &HeightPatchView {
                origin: self.origin,
                spacing: self.spacing,
                cols: self.cols,
                rows: self.rows,
                samples: &self.samples,
                unset_sentinel: self.unset_sentinel,
                edge_radius_sq: self.edge_radius_sq,
            },
            x,
            z,
        )
    }

    /// World rectangle `(min_x, min_z, max_x, max_z)` spanned by this patch.
    #[must_use]
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        (
            self.origin[0],
            self.origin[1],
            self.origin[0] + self.cols.saturating_sub(1) as f32 * self.spacing,
            self.origin[1] + self.rows.saturating_sub(1) as f32 * self.spacing,
        )
    }
}

impl StateHash for HeightPatch {
    fn hash_into(&self, mix: &mut Mix) {
        self.origin.hash_into(mix);
        mix.f32(self.spacing);
        mix.u64(self.cols as u64);
        mix.u64(self.rows as u64);
        self.samples.hash_into(mix);
        mix.f32(self.unset_sentinel);
        mix.f32(self.edge_radius_sq);
        self.is_shaft.hash_into(mix);
    }
}

impl DetState for HeightPatch {
    const STATE_TAG: [u8; 8] = *b"hpatch01";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.origin[0]);
        w.f32(self.origin[1]);
        w.f32(self.spacing);
        w.u32(self.cols as u32);
        w.u32(self.rows as u32);
        w.length(self.samples.len());
        for &s in &self.samples {
            w.f32(s);
        }
        w.f32(self.unset_sentinel);
        w.f32(self.edge_radius_sq);
        w.bool(self.is_shaft);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let origin = [r.f32()?, r.f32()?];
        let spacing = r.f32()?;
        let cols = r.u32()? as usize;
        let rows = r.u32()? as usize;
        let len = r.length()?;
        let mut samples = Vec::with_capacity(len.min(256));
        for _ in 0..len {
            samples.push(r.f32()?);
        }
        let unset_sentinel = r.f32()?;
        let edge_radius_sq = r.f32()?;
        let is_shaft = r.bool()?;
        Ok(Self {
            origin,
            spacing,
            cols,
            rows,
            samples,
            unset_sentinel,
            edge_radius_sq,
            is_shaft,
        })
    }
}

/// Why [`HeightGrid::new`] refused its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeightGridError {
    /// A grid needs at least 2 x 2 samples.
    TooSmall {
        /// Columns given.
        cols: usize,
        /// Rows given.
        rows: usize,
    },
    /// The sample count is not `cols * rows`.
    SampleCount {
        /// `cols * rows`.
        expected: usize,
        /// Samples given.
        got: usize,
    },
    /// The spacing is not a finite number above 0.
    BadSpacing,
    /// A cell hole mask was non-empty and its length was not `(cols - 1) * (rows - 1)`.
    HoleMaskCount {
        /// `(cols - 1) * (rows - 1)`.
        expected: usize,
        /// Mask entries given.
        got: usize,
    },
}

impl core::fmt::Display for HeightGridError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            HeightGridError::TooSmall { cols, rows } => {
                write!(
                    f,
                    "a height grid needs at least 2 x 2 samples, got {cols} x {rows}"
                )
            }
            HeightGridError::SampleCount { expected, got } => {
                write!(
                    f,
                    "a height grid of this size needs {expected} samples, got {got}"
                )
            }
            HeightGridError::BadSpacing => f.write_str("a height grid's spacing must be finite and above 0"),
            HeightGridError::HoleMaskCount { expected, got } => {
                write!(
                    f,
                    "a height grid hole mask of this size needs {expected} entries, got {got}"
                )
            }
        }
    }
}

impl std::error::Error for HeightGridError {}

/// The highest sample of each tile of `n x n` cells, `n` the [`PeakBound::tile_cells`] (the last tile of a
/// row or column may be narrower): tile `(tx, tz)` covers cells `tx * n .. tx * n + n` along the stored
/// columns, so every sample on those cells' corners, `tx * n ..= tx * n + n` (the far edge shared with the
/// next tile), and the same along the rows. A derived cache, never hashed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Peaks {
    cols: usize,
    max: Vec<f32>,
    /// Derived per-tile upper bound for cells evaluated on `[-1, 1] x [-1, 1]` under
    /// [`CellRule::TruncateWorld`]; empty under [`CellRule::Floor`].
    neg_max: Vec<f32>,
}

impl Peaks {
    /// Tiles per row.
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// The tile maxima, row-major.
    #[must_use]
    pub fn maxima(&self) -> &[f32] {
        &self.max
    }
}

/// A square-lattice height grid (module docs).
#[derive(Clone, Debug, PartialEq)]
pub struct HeightGrid {
    frame: GridFrame,
    interp: HeightInterp,
    edge_rule: EdgeRule,
    cell_rule: CellRule,
    cols: usize,
    rows: usize,
    max_x: usize,
    max_z: usize,
    samples: Vec<f32>,
    /// Optional per-cell hole/shaft mask (`(cols - 1) * (rows - 1)` entries, row-major in world
    /// cell order; empty means no holes). [`CELL_SOLID`] = solid, [`CELL_HOLE`] = hole,
    /// [`CELL_SHAFT`] = open shaft.
    cell_holes: Vec<u8>,
    /// Optional rectangular ground patches combined under `patch_rule`.
    patches: Vec<HeightPatch>,
    patch_rule: PatchRule,
    /// The lowest decoded sample, for the peak bound's rounding margin.
    lowest: f32,
    bound: PeakBound,
    peaks: Peaks,
}

impl HeightGrid {
    /// A grid of `cols x rows` samples, row-major (`samples[iz * cols + ix]`), placed by `frame`, with
    /// [`PeakBound::REGIA`] (see [`HeightGrid::with_peak_bound`]).
    ///
    /// # Errors
    ///
    /// [`HeightGridError`] when the grid is smaller than 2 x 2, the sample count is not `cols * rows`, or
    /// the spacing is not a finite number above 0.
    pub fn new(
        frame: GridFrame,
        interp: HeightInterp,
        cols: usize,
        rows: usize,
        samples: Vec<f32>,
    ) -> Result<Self, HeightGridError> {
        if cols < 2 || rows < 2 {
            return Err(HeightGridError::TooSmall { cols, rows });
        }
        let expected = cols
            .checked_mul(rows)
            .ok_or(HeightGridError::TooSmall { cols, rows })?;
        if samples.len() != expected {
            return Err(HeightGridError::SampleCount {
                expected,
                got: samples.len(),
            });
        }
        if !(frame.spacing.is_finite() && frame.spacing > 0.0) {
            return Err(HeightGridError::BadSpacing);
        }
        let mut grid = HeightGrid {
            frame,
            interp,
            edge_rule: EdgeRule::Clamp,
            cell_rule: CellRule::Floor,
            cols,
            rows,
            max_x: cols - 1,
            max_z: rows - 1,
            samples,
            cell_holes: Vec::new(),
            patches: Vec::new(),
            patch_rule: PatchRule::MinWithGrid,
            lowest: 0.0,
            bound: PeakBound::REGIA,
            peaks: Peaks::default(),
        };
        grid.rebuild_peaks();
        Ok(grid)
    }

    /// Recompute the derived lowest sample and peak-tile cache after mutating samples.
    pub fn rebuild_peaks(&mut self) {
        self.lowest = (0..self.rows)
            .flat_map(|iz| (0..self.cols).map(move |ix| (ix, iz)))
            .fold(f32::MAX, |lo, (ix, iz)| det_min(lo, self.sample(ix, iz)));
        self.peaks = self.build_peaks();
    }

    /// Incrementally refresh only the peak tiles overlapping the half-open stored sample rectangle
    /// `[col_start, col_end) × [row_start, row_end)` and widen the derived `lowest` bound.
    ///
    /// Runs in `O(dirty)` instead of scanning the full grid, keeping every refreshed tile equal to
    /// [`Self::rebuild_peaks`].
    pub fn rebuild_peaks_rect(&mut self, col_start: usize, col_end: usize, row_start: usize, row_end: usize) {
        let c0 = col_start.min(self.cols);
        let c1 = col_end.min(self.cols);
        let r0 = row_start.min(self.rows);
        let r1 = row_end.min(self.rows);
        if c0 >= c1 || r0 >= r1 || self.max_x == 0 || self.max_z == 0 {
            return;
        }
        let n = self.bound.tile();
        let tile_cols = self.max_x.div_ceil(n);
        let tile_rows = self.max_z.div_ceil(n);
        if self.peaks.cols != tile_cols || self.peaks.max.len() != tile_cols * tile_rows {
            self.rebuild_peaks();
            return;
        }
        for iz in r0..r1 {
            for ix in c0..c1 {
                self.lowest = det_min(self.lowest, self.sample(ix, iz));
            }
        }
        // Sample `s` on a tile boundary belongs to both adjacent peak tiles.
        let tx0 = c0.saturating_sub(1) / n;
        let tx1 = (c1 - 1).min(self.max_x) / n;
        let tz0 = r0.saturating_sub(1) / n;
        let tz1 = (r1 - 1).min(self.max_z) / n;
        let tx1 = tx1.min(tile_cols - 1);
        let tz1 = tz1.min(tile_rows - 1);
        let track_neg = !self.peaks.neg_max.is_empty();
        for tz in tz0..=tz1 {
            let zs = tz * n..=((tz + 1) * n).min(self.max_z);
            for tx in tx0..=tx1 {
                let xs = tx * n..=((tx + 1) * n).min(self.max_x);
                let mut top = f32::NEG_INFINITY;
                for iz in zs.clone() {
                    for ix in xs.clone() {
                        top = det_max(top, self.sample(ix, iz));
                    }
                }
                self.peaks.max[tz * tile_cols + tx] = top;
                if track_neg {
                    self.peaks.neg_max[tz * tile_cols + tx] = self.tile_extrapolated_max(tx, tz, top);
                }
            }
        }
    }

    /// Set the boundary handling rule ([`EdgeRule::Clamp`] by default).
    #[must_use]
    pub fn with_edge_rule(mut self, edge_rule: EdgeRule) -> Self {
        self.edge_rule = edge_rule;
        self
    }

    /// The active boundary handling rule.
    #[must_use]
    pub fn edge_rule(&self) -> EdgeRule {
        self.edge_rule
    }

    /// Set how world coordinates select their cell index ([`CellRule::Floor`] by default).
    #[must_use]
    pub fn with_cell_rule(mut self, cell_rule: CellRule) -> Self {
        self.cell_rule = cell_rule;
        self.peaks = self.build_peaks();
        self
    }

    /// The active cell-index selection rule.
    #[must_use]
    pub fn cell_rule(&self) -> CellRule {
        self.cell_rule
    }

    /// Attach a per-cell hole/shaft mask (`(cols - 1) * (rows - 1)` entries in row-major world
    /// cell order, or empty for no holes).
    ///
    /// # Errors
    ///
    /// [`HeightGridError::HoleMaskCount`] when `mask` is non-empty and its length does not match
    /// `(cols - 1) * (rows - 1)`.
    pub fn with_hole_mask(mut self, mask: Vec<u8>) -> Result<Self, HeightGridError> {
        let expected = self.max_x * self.max_z;
        if !mask.is_empty() && mask.len() != expected {
            return Err(HeightGridError::HoleMaskCount {
                expected,
                got: mask.len(),
            });
        }
        self.cell_holes = mask;
        Ok(self)
    }

    /// Mark world-ordered cell `(col, row)` with `mask_value` ([`CELL_SOLID`], [`CELL_HOLE`], or
    /// [`CELL_SHAFT`]). Out-of-range coordinates are ignored.
    pub fn set_cell_mask(&mut self, col: usize, row: usize, mask_value: u8) {
        if col >= self.max_x || row >= self.max_z {
            return;
        }
        if self.cell_holes.is_empty() {
            if mask_value == CELL_SOLID {
                return;
            }
            self.cell_holes = vec![CELL_SOLID; self.max_x * self.max_z];
        }
        self.cell_holes[row * self.max_x + col] = mask_value;
    }

    /// Mark or clear a hole on world-ordered cell `(col, row)`.
    pub fn set_cell_hole(&mut self, col: usize, row: usize, is_hole: bool) {
        self.set_cell_mask(col, row, if is_hole { CELL_HOLE } else { CELL_SOLID });
    }

    /// Per-cell hole/shaft mask (empty when no holes are set).
    #[must_use]
    pub fn cell_mask(&self) -> &[u8] {
        &self.cell_holes
    }

    /// Whether world-ordered cell `(col, row)` is marked as a hole or shaft.
    #[inline]
    #[must_use]
    pub fn is_cell_hole(&self, col: usize, row: usize) -> bool {
        if self.cell_holes.is_empty() || col >= self.max_x || row >= self.max_z {
            return false;
        }
        self.cell_holes[row * self.max_x + col] != CELL_SOLID
    }

    /// Whether world-ordered cell `(col, row)` is marked as an open shaft ([`CELL_SHAFT`]).
    #[inline]
    #[must_use]
    pub fn is_cell_shaft(&self, col: usize, row: usize) -> bool {
        if self.cell_holes.is_empty() || col >= self.max_x || row >= self.max_z {
            return false;
        }
        self.cell_holes[row * self.max_x + col] == CELL_SHAFT
    }

    /// Whether world `(x, z)` falls inside a hole or shaft cell on this grid's cell mask.
    #[must_use]
    pub fn is_hole_at(&self, x: f32, z: f32) -> bool {
        if self.cell_holes.is_empty() {
            return false;
        }
        let Some((ix, iz)) = self.world_cell_at(x, z) else {
            return false;
        };
        self.is_cell_hole(ix, iz)
    }

    /// Whether world `(x, z)` falls inside a shaft cell ([`CELL_SHAFT`]) or a shaft
    /// [`HeightPatch`].
    #[must_use]
    pub fn is_shaft_at(&self, x: f32, z: f32) -> bool {
        if !self.cell_holes.is_empty()
            && let Some((ix, iz)) = self.world_cell_at(x, z)
            && self.is_cell_shaft(ix, iz)
        {
            return true;
        }
        self.patches
            .iter()
            .find(|p| p.sample(x, z).is_some())
            .is_some_and(|p| p.is_shaft)
    }

    /// Attach rectangular height patches combined with the grid under `rule`.
    #[must_use]
    pub fn with_patches(mut self, patches: Vec<HeightPatch>, rule: PatchRule) -> Self {
        self.patches = patches;
        self.patch_rule = rule;
        self
    }

    /// Attached height patches.
    #[must_use]
    pub fn patches(&self) -> &[HeightPatch] {
        &self.patches
    }

    /// Active patch combination rule.
    #[must_use]
    pub fn patch_rule(&self) -> PatchRule {
        self.patch_rule
    }

    /// Raw stored samples in row-major order (before [`GridFrame::height_scale`]).
    #[must_use]
    pub fn raw_samples(&self) -> &[f32] {
        &self.samples
    }

    /// Set raw stored sample `(ix, iz)` (stored column order). Caller must call
    /// [`HeightGrid::rebuild_peaks`] after a batch of mutations.
    pub fn set_raw_sample(&mut self, ix: usize, iz: usize, raw: f32) {
        if ix < self.cols && iz < self.rows {
            self.samples[iz * self.cols + ix] = raw;
        }
    }

    /// World-ordered cell `(ix, iz)` holding `(x, z)` under the grid's [`EdgeRule`] and
    /// [`CellRule`], or `None` if out of range.
    pub(crate) fn world_cell_at(&self, x: f32, z: f32) -> Option<(usize, usize)> {
        let kx = (x - self.frame.origin[0]) / self.frame.spacing;
        let kz = self.row_unclamped(z);
        let cx = self.edge_rule.map(kx, self.max_x)?;
        let cz = self.edge_rule.map(kz, self.max_z)?;
        match self.cell_rule {
            CellRule::Floor => {
                let ix = (cx.floor() as usize).min(self.max_x - 1);
                let iz = (cz.floor() as usize).min(self.max_z - 1);
                Some((ix, iz))
            }
            CellRule::TruncateWorld => {
                let (ix, _) = self.cell_and_frac(x, self.frame.origin[0], kx, self.max_x);
                let (iz, _) = self.cell_and_frac(z, self.frame.origin[1], kz, self.max_z);
                Some((ix, iz))
            }
        }
    }

    /// Whether `(x, z)` lies inside the grid's domain under [`HeightGrid::edge_rule`] and is not a
    /// hole cell.
    #[must_use]
    pub fn contains_ground(&self, x: f32, z: f32) -> bool {
        if self.edge_rule.map(self.column_unclamped(x), self.max_x).is_none()
            || self.edge_rule.map(self.row_unclamped(z), self.max_z).is_none()
        {
            return false;
        }
        !self.is_hole_at(x, z)
    }

    /// Fallible height query: returns `None` outside the grid under [`EdgeRule::NoneOutside`] /
    /// [`EdgeRule::Custom`] or inside a hole cell, otherwise `Some(base_height(x, z))`.
    #[must_use]
    pub fn sample_checked(&self, x: f32, z: f32) -> Option<f32> {
        if !self.contains_ground(x, z) {
            return None;
        }
        Some(self.base_height(x, z))
    }

    /// The grid with its peak tiles rebuilt under `bound`.
    #[must_use]
    pub fn with_peak_bound(mut self, bound: PeakBound) -> Self {
        self.bound = bound;
        self.peaks = self.build_peaks();
        self
    }

    /// The peak bound's parameters.
    #[must_use]
    pub fn peak_bound(&self) -> &PeakBound {
        &self.bound
    }

    /// World `(x, z)` as fractional lattice coordinates `(column, row)` in stored order, not clamped:
    /// `column = (x - origin_x) / spacing` (`(cols - 1) - that` on a mirrored grid), `row = (z - origin_z) /
    /// spacing`.
    #[must_use]
    pub fn lattice(&self, x: f32, z: f32) -> [f32; 2] {
        [self.column_unclamped(x), self.row_unclamped(z)]
    }

    /// The frame the grid was built with.
    #[must_use]
    pub fn frame(&self) -> &GridFrame {
        &self.frame
    }

    /// The interpolation.
    #[must_use]
    pub fn interp(&self) -> HeightInterp {
        self.interp
    }

    /// Sample columns.
    #[must_use]
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Sample rows.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The extent the columns cover under the frame's convention, metres.
    #[must_use]
    pub fn extent(&self) -> [f32; 2] {
        let c = self.frame.convention;
        [
            c.extent(self.frame.spacing, self.cols),
            c.extent(self.frame.spacing, self.rows),
        ]
    }

    /// The peak tiles.
    #[must_use]
    pub fn peaks(&self) -> &Peaks {
        &self.peaks
    }

    /// Sample `(ix, iz)` in metres (`height_scale.apply(stored)`), stored column order.
    /// Out-of-range indices read the nearest edge sample.
    #[must_use]
    pub fn sample(&self, ix: usize, iz: usize) -> f32 {
        let (ix, iz) = (ix.min(self.max_x), iz.min(self.max_z));
        self.frame.height_scale.apply(self.samples[iz * self.cols + ix])
    }

    /// The two-triangle rule, if the grid uses one.
    fn triangle_rule(&self) -> Option<(Diagonal, DiagonalTie, TriangleForm)> {
        match self.interp {
            HeightInterp::TwoTriangle { diagonal, tie, form } => Some((diagonal, tie, form)),
            HeightInterp::Bilinear | HeightInterp::BilinearDiff | HeightInterp::Custom(_) => None,
        }
    }

    /// The custom functions, if the grid uses them.
    fn custom(&self) -> Option<CustomInterp> {
        match self.interp {
            HeightInterp::Custom(c) => Some(c),
            HeightInterp::Bilinear | HeightInterp::BilinearDiff | HeightInterp::TwoTriangle { .. } => None,
        }
    }

    /// World `x` as a fractional stored column, not clamped.
    fn column_unclamped(&self, x: f32) -> f32 {
        let along = (x - self.frame.origin[0]) / self.frame.spacing;
        if self.frame.mirror_x {
            self.max_x as f32 - along
        } else {
            along
        }
    }

    /// World `z` as a fractional row, not clamped.
    fn row_unclamped(&self, z: f32) -> f32 {
        (z - self.frame.origin[1]) / self.frame.spacing
    }

    /// World `x` as a fractional stored column, mapped under [`HeightGrid::edge_rule`] (clamped
    /// fallback on out-of-range).
    fn column(&self, x: f32) -> f32 {
        let k = self.column_unclamped(x);
        if self.edge_rule.is_clamp() {
            clamp_keep_sign(k, 0.0, self.max_x as f32)
        } else {
            self.edge_rule
                .map(k, self.max_x)
                .unwrap_or_else(|| clamp_keep_sign(k, 0.0, self.max_x as f32))
        }
    }

    /// World `z` as a fractional row, mapped under [`HeightGrid::edge_rule`] (clamped fallback on
    /// out-of-range).
    fn row(&self, z: f32) -> f32 {
        let k = self.row_unclamped(z);
        if self.edge_rule.is_clamp() {
            clamp_keep_sign(k, 0.0, self.max_z as f32)
        } else {
            self.edge_rule
                .map(k, self.max_z)
                .unwrap_or_else(|| clamp_keep_sign(k, 0.0, self.max_z as f32))
        }
    }

    /// Analytic upper bound of world-ordered cell `(world_ix, iz)` over `[-1, 1] x [-1, 1]` for
    /// [`CellRule::TruncateWorld`] negative-coordinate queries.
    fn cell_extrapolated_max(&self, world_ix: usize, iz: usize) -> f32 {
        let stored = |c: usize| if self.frame.mirror_x { self.max_x - c } else { c };
        let h00 = self.sample(stored(world_ix), iz);
        let h10 = self.sample(stored(world_ix + 1), iz);
        let h01 = self.sample(stored(world_ix), iz + 1);
        let h11 = self.sample(stored(world_ix + 1), iz + 1);
        let mut top = det_max(det_max(h00, h10), det_max(h01, h11));
        match self.interp {
            HeightInterp::TwoTriangle { diagonal, .. } => {
                if diagonal.rising(world_ix, iz) {
                    // Rising first (v <= u): du = h10 - h00, dv = h11 - h10.
                    let du1 = h10 - h00;
                    let dv1 = h11 - h10;
                    // Rising second (v >= u): du = h11 - h01, dv = h01 - h00.
                    let du2 = h11 - h01;
                    let dv2 = h01 - h00;
                    for v in [
                        h00 - dv1,
                        h10 - dv1,
                        (h00 - du1) - dv1,
                        h00 - du2,
                        h01 - du2,
                        (h00 - du2) - dv2,
                    ] {
                        top = det_max(top, v);
                    }
                } else {
                    // Falling first (u + v <= 1): du = h10 - h00, dv = h01 - h00.
                    let du = h10 - h00;
                    let dv = h01 - h00;
                    for v in [
                        h00 - du,
                        h00 - dv,
                        (h00 - du) + dv,
                        (h00 + du) - dv,
                        (h00 - du) - dv,
                    ] {
                        top = det_max(top, v);
                    }
                }
            }
            HeightInterp::Bilinear | HeightInterp::BilinearDiff => {
                let xm1_0 = h00 - (h10 - h00);
                let xm1_1 = h01 - (h11 - h01);
                let x0_m1 = h00 - (h01 - h00);
                let x1_m1 = h10 - (h11 - h10);
                let xm1_m1 = xm1_0 - (xm1_1 - xm1_0);
                for v in [xm1_0, xm1_1, x0_m1, x1_m1, xm1_m1] {
                    top = det_max(top, v);
                }
            }
            HeightInterp::Custom(_) => {}
        }
        top
    }

    /// `top` raised to the highest value [`CellRule::TruncateWorld`] extrapolates out of the cells
    /// of peak tile `(tx, tz)`.
    fn tile_extrapolated_max(&self, tx: usize, tz: usize, top: f32) -> f32 {
        let n = self.bound.tile();
        let cell_z_end = ((tz + 1) * n).min(self.max_z);
        let cell_x_end = ((tx + 1) * n).min(self.max_x);
        let mut ntop = top;
        for iz in tz * n..cell_z_end {
            for sc in tx * n..cell_x_end {
                let world_ix = if self.frame.mirror_x {
                    (self.max_x - 1) - sc
                } else {
                    sc
                };
                ntop = det_max(ntop, self.cell_extrapolated_max(world_ix, iz));
            }
        }
        ntop
    }

    fn build_peaks(&self) -> Peaks {
        let n = self.bound.tile();
        let (cols, rows) = (self.max_x.div_ceil(n), self.max_z.div_ceil(n));
        let mut max = Vec::with_capacity(cols * rows);
        let track_neg = self.cell_rule == CellRule::TruncateWorld;
        let mut neg_max = if track_neg {
            Vec::with_capacity(cols * rows)
        } else {
            Vec::new()
        };
        for tz in 0..rows {
            let zs = tz * n..=((tz + 1) * n).min(self.max_z);
            for tx in 0..cols {
                let xs = tx * n..=((tx + 1) * n).min(self.max_x);
                let top = zs
                    .clone()
                    .flat_map(|iz| xs.clone().map(move |ix| (ix, iz)))
                    .fold(f32::NEG_INFINITY, |top, (ix, iz)| {
                        det_max(top, self.sample(ix, iz))
                    });
                max.push(top);
                if track_neg {
                    neg_max.push(self.tile_extrapolated_max(tx, tz, top));
                }
            }
        }
        Peaks { cols, max, neg_max }
    }

    /// The tiles holding the cells a clamped lattice coordinate range `[lo, hi]` touches (a coordinate on
    /// the far edge belongs to the last cell), widened by the bound's padding.
    fn tile_span(&self, lo: f32, hi: f32, max: usize) -> core::ops::RangeInclusive<usize> {
        let cell = |c: f32| {
            let i = c as usize;
            i.min(max - 1)
        };
        let (pad, n) = (self.bound.pad_cells, self.bound.tile());
        let first = cell(lo).saturating_sub(pad);
        let last = cell(hi).saturating_add(pad).min(max - 1);
        first / n..=last / n
    }

    /// The tile span widened to also include any cells selected by [`CellRule::TruncateWorld`]
    /// along the segment endpoints `world_ends`.
    fn tile_span_trunc(
        &self,
        stored_bounds: [f32; 2],
        world_ends: [f32; 2],
        origin: f32,
        max: usize,
        mirror: bool,
    ) -> core::ops::RangeInclusive<usize> {
        let [lo, hi] = stored_bounds;
        let [wa, wb] = world_ends;
        let max_cell = max - 1;
        let cell = |c: f32| {
            let i = c as usize;
            i.min(max_cell)
        };
        let trunc_stored = |w: f32| {
            let s = self.frame.spacing;
            let cell_f = (w / s).trunc() - (origin / s).trunc();
            let world_i = if !cell_f.is_finite() || cell_f <= 0.0 {
                0
            } else if cell_f >= max_cell as f32 {
                max_cell
            } else {
                cell_f as usize
            };
            if mirror { max_cell - world_i } else { world_i }
        };
        let (c_lo, c_hi) = (cell(lo), cell(hi));
        let (ta, tb) = (trunc_stored(wa), trunc_stored(wb));
        let (pad, n) = (self.bound.pad_cells, self.bound.tile());
        let first = c_lo.min(ta.min(tb)).saturating_sub(pad);
        let last = c_hi.max(ta.max(tb)).saturating_add(pad).min(max_cell);
        first / n..=last / n
    }

    /// A height at or above every point of the grid's surface under the level segment from `a` to `b`
    /// (world `[x, y, z]`, `y` ignored), displacement aside: the highest peak tile over the cells the
    /// segment's bounding box covers, plus a margin for the interpolation's rounding ([`PeakBound`] has
    /// the exact steps). `None` when a coordinate is not finite, for a [`CustomInterp`] that is not
    /// `within_cell`, when a segment leaves the grid under [`EdgeRule::Extrapolate`], or when
    /// [`CellRule::TruncateWorld`] is used with a non-integer-aligned origin.
    #[must_use]
    pub fn peak_between(&self, a: [f32; 3], b: [f32; 3]) -> Option<f32> {
        if ![a[0], a[2], b[0], b[2]].iter().all(|v| v.is_finite()) {
            return None;
        }
        if self.custom().is_some_and(|c| !c.within_cell) {
            return None;
        }
        if !self.patches.is_empty() && !matches!(self.patch_rule, PatchRule::MinWithGrid) {
            return None;
        }
        let trunc = self.cell_rule == CellRule::TruncateWorld;
        let neg = trunc && (a[0] < 0.0 || b[0] < 0.0 || a[2] < 0.0 || b[2] < 0.0);
        if trunc {
            let s = self.frame.spacing;
            let aligned =
                (self.frame.origin[0] / s).fract() == 0.0 && (self.frame.origin[1] / s).fract() == 0.0;
            if !aligned {
                return None;
            }
        }
        let (ca, cb, ra, rb) = if self.edge_rule.is_clamp() {
            (
                self.column(a[0]),
                self.column(b[0]),
                self.row(a[2]),
                self.row(b[2]),
            )
        } else if self.edge_rule.is_extrapolate() {
            let (ca, cb) = (self.column_unclamped(a[0]), self.column_unclamped(b[0]));
            let (ra, rb) = (self.row_unclamped(a[2]), self.row_unclamped(b[2]));
            let (mx, mz) = (self.max_x as f32, self.max_z as f32);
            if ca < 0.0 || ca > mx || cb < 0.0 || cb > mx || ra < 0.0 || ra > mz || rb < 0.0 || rb > mz {
                return None;
            }
            (ca, cb, ra, rb)
        } else {
            return None;
        };
        let (lo_x, hi_x) = (det_min(ca, cb), det_max(ca, cb));
        let (lo_z, hi_z) = (det_min(ra, rb), det_max(ra, rb));
        let xs = if neg {
            self.tile_span_trunc(
                [lo_x, hi_x],
                [a[0], b[0]],
                self.frame.origin[0],
                self.max_x,
                self.frame.mirror_x,
            )
        } else {
            self.tile_span(lo_x, hi_x, self.max_x)
        };
        let zs = if neg {
            self.tile_span_trunc(
                [lo_z, hi_z],
                [a[2], b[2]],
                self.frame.origin[1],
                self.max_z,
                false,
            )
        } else {
            self.tile_span(lo_z, hi_z, self.max_z)
        };
        let p = &self.peaks;
        let table = if neg && !p.neg_max.is_empty() {
            &p.neg_max
        } else {
            &p.max
        };
        let top = zs
            .flat_map(|tz| xs.clone().map(move |tx| table[tz * p.cols + tx]))
            .fold(f32::NEG_INFINITY, det_max);
        let rel_margin = match self.bound.margin {
            PeakMargin::TopAndLowest => (top.abs() + self.lowest.abs()) * self.bound.relative,
            PeakMargin::TopOnly => top.abs() * self.bound.relative,
        };
        if neg && self.bound.negative_side_scale != 1.0 {
            Some(top + (rel_margin + self.bound.absolute) * self.bound.negative_side_scale)
        } else {
            Some((top + rel_margin) + self.bound.absolute)
        }
    }

    /// Whether march points `i` and `j` of `steps` from `p0` along `d` (point `k` at `p0 + d * t`, `t = k /
    /// steps` as `f32`, per axis one multiply then one add) are both at or above
    /// [`HeightGrid::peak_between`] of the two, so the straight run between them is above the undisplaced
    /// surface. `false` when a point is not a number.
    #[must_use]
    pub fn above_run(&self, p0: [f32; 3], d: [f32; 3], i: usize, j: usize, steps: usize) -> bool {
        let point = |k: usize| {
            let t = k as f32 / steps as f32;
            [0, 1, 2].map(|c| p0[c] + d[c] * t)
        };
        let (a, b) = (point(i), point(j));
        let Some(top) = self.peak_between(a, b) else {
            return false;
        };
        a[1] >= top && b[1] >= top
    }

    /// The grid's own height at world `(x, z)`, metres, ignoring any attached [`HeightPatch`]es
    /// and displacement.
    #[must_use]
    pub fn grid_base_height(&self, x: f32, z: f32) -> f32 {
        if let Some(rule) = self.triangle_rule() {
            return self.triangle(x, z, rule).0;
        }
        if let Some(c) = self.custom() {
            return (c.height)(self, x, z);
        }
        if matches!(self.interp, HeightInterp::BilinearDiff) {
            if self.edge_rule.is_extrapolate() || self.cell_rule != CellRule::Floor {
                let kx = (x - self.frame.origin[0]) / self.frame.spacing;
                let kz = self.row_unclamped(z);
                let (ix, tx) = self.cell_and_frac(x, self.frame.origin[0], kx, self.max_x);
                let (iz, tz) = self.cell_and_frac(z, self.frame.origin[1], kz, self.max_z);
                let stored = |c: usize| if self.frame.mirror_x { self.max_x - c } else { c };
                let h00 = self.sample(stored(ix), iz);
                let h10 = self.sample(stored(ix + 1), iz);
                let h01 = self.sample(stored(ix), iz + 1);
                let h11 = self.sample(stored(ix + 1), iz + 1);
                let top = h00 + (h10 - h00) * tx;
                let bottom = h01 + (h11 - h01) * tx;
                return top + (bottom - top) * tz;
            }
            let fx = if self.edge_rule.is_clamp() {
                det_clamp(self.column_unclamped(x), 0.0, self.max_x as f32)
            } else {
                self.column(x)
            };
            let fz = if self.edge_rule.is_clamp() {
                det_clamp(self.row_unclamped(z), 0.0, self.max_z as f32)
            } else {
                self.row(z)
            };
            let ix = fx.floor() as usize;
            let iz = fz.floor() as usize;
            let ix1 = (ix + 1).min(self.max_x);
            let iz1 = (iz + 1).min(self.max_z);
            let tx = fx - ix as f32;
            let tz = fz - iz as f32;
            let h00 = self.sample(ix, iz);
            let h10 = self.sample(ix1, iz);
            let h01 = self.sample(ix, iz1);
            let h11 = self.sample(ix1, iz1);
            let top = h00 + (h10 - h00) * tx;
            let bottom = h01 + (h11 - h01) * tx;
            return top + (bottom - top) * tz;
        }
        if self.edge_rule.is_extrapolate() || self.cell_rule != CellRule::Floor {
            let kx = (x - self.frame.origin[0]) / self.frame.spacing;
            let kz = self.row_unclamped(z);
            let (ix, tx) = self.cell_and_frac(x, self.frame.origin[0], kx, self.max_x);
            let (iz, tz) = self.cell_and_frac(z, self.frame.origin[1], kz, self.max_z);
            let stored = |c: usize| if self.frame.mirror_x { self.max_x - c } else { c };
            let a = self.sample(stored(ix), iz) * (1.0 - tx) + self.sample(stored(ix + 1), iz) * tx;
            let b = self.sample(stored(ix), iz + 1) * (1.0 - tx) + self.sample(stored(ix + 1), iz + 1) * tx;
            return a * (1.0 - tz) + b * tz;
        }
        let (fx, fz) = (self.column(x), self.row(z));
        let (ix, iz) = (fx as usize, fz as usize);
        let (tx, tz) = (fx - ix as f32, fz - iz as f32);
        let (ix1, iz1) = ((ix + 1).min(self.max_x), (iz + 1).min(self.max_z));
        let a = self.sample(ix, iz) * (1.0 - tx) + self.sample(ix1, iz) * tx;
        let b = self.sample(ix, iz1) * (1.0 - tx) + self.sample(ix1, iz1) * tx;
        a * (1.0 - tz) + b * tz
    }

    /// The grid's height at world `(x, z)`, metres, including attached [`HeightPatch`]es under
    /// [`HeightGrid::patch_rule`], without any displacement.
    #[must_use]
    pub fn base_height(&self, x: f32, z: f32) -> f32 {
        let grid_h = self.grid_base_height(x, z);
        if !self.patches.is_empty() {
            for patch in &self.patches {
                if let Some(ph) = patch.sample(x, z) {
                    return self.patch_rule.combine(grid_h, ph);
                }
            }
        }
        grid_h
    }

    /// The grid's height plus `field`'s displacement at `(x, z)` (just the grid for `None`).
    #[must_use]
    pub fn height_with(&self, x: f32, z: f32, field: Option<&DisplacementField>) -> f32 {
        let base = self.base_height(x, z);
        match field {
            None => base,
            Some(f) => base + f.displacement(x, z),
        }
    }

    /// World-ordered cell index `0..=max - 1` and cell-local offset `u` for world coordinate
    /// `coord` with unclamped lattice coordinate `k = (coord - origin) / spacing`.
    #[inline]
    fn cell_and_frac(&self, coord: f32, origin: f32, k: f32, max: usize) -> (usize, f32) {
        let max_cell = max - 1;
        let clamp_cell = |cell_f: f32| -> usize {
            if !cell_f.is_finite() {
                if cell_f.is_infinite() && cell_f.is_sign_positive() {
                    max_cell
                } else {
                    0
                }
            } else if cell_f <= 0.0 {
                0
            } else if cell_f >= max_cell as f32 {
                max_cell
            } else {
                cell_f as usize
            }
        };
        let trunc_world_cell = |w: f32| -> usize {
            let s = self.frame.spacing;
            let cell_f = (w / s).trunc() - (origin / s).trunc();
            clamp_cell(cell_f)
        };
        match self.edge_rule {
            EdgeRule::Extrapolate => {
                let i = match self.cell_rule {
                    CellRule::Floor => clamp_cell(k.floor()),
                    CellRule::TruncateWorld => trunc_world_cell(coord),
                };
                (i, k - i as f32)
            }
            EdgeRule::Clamp => match self.cell_rule {
                CellRule::Floor => {
                    let c = clamp_keep_sign(k, 0.0, max as f32);
                    let i = (c as usize).min(max_cell);
                    (i, c - i as f32)
                }
                CellRule::TruncateWorld => {
                    let max_f = max as f32;
                    if k < 0.0 {
                        (0, 0.0)
                    } else if k > max_f {
                        (max_cell, 1.0)
                    } else if !k.is_finite() {
                        (0, k)
                    } else {
                        let i = trunc_world_cell(coord);
                        (i, k - i as f32)
                    }
                }
            },
            EdgeRule::NoneOutside => match self.cell_rule {
                CellRule::Floor => {
                    let c = self
                        .edge_rule
                        .map(k, max)
                        .unwrap_or_else(|| clamp_keep_sign(k, 0.0, max as f32));
                    let i = (c as usize).min(max_cell);
                    (i, c - i as f32)
                }
                CellRule::TruncateWorld => {
                    let max_f = max as f32;
                    if k < 0.0 {
                        (0, 0.0)
                    } else if k > max_f {
                        (max_cell, 1.0)
                    } else if !k.is_finite() {
                        (0, k)
                    } else {
                        let i = trunc_world_cell(coord);
                        (i, k - i as f32)
                    }
                }
            },
            EdgeRule::Wrap | EdgeRule::Custom(_) => {
                let c = self
                    .edge_rule
                    .map(k, max)
                    .unwrap_or_else(|| clamp_keep_sign(k, 0.0, max as f32));
                match self.cell_rule {
                    CellRule::Floor => {
                        let i = (c as usize).min(max_cell);
                        (i, c - i as f32)
                    }
                    CellRule::TruncateWorld => {
                        let mapped_coord = origin + c * self.frame.spacing;
                        let i = trunc_world_cell(mapped_coord);
                        (i, c - i as f32)
                    }
                }
            }
        }
    }

    /// The triangle under `(x, z)`: its height and slope `(d/dx, d/dz)` (module docs).
    fn triangle(&self, x: f32, z: f32, rule: (Diagonal, DiagonalTie, TriangleForm)) -> (f32, [f32; 2]) {
        let (diagonal, tie, form) = rule;
        // World-ordered lattice coordinates: the mirror is applied to the sample reads below.
        let (kx, kz) = (
            (x - self.frame.origin[0]) / self.frame.spacing,
            self.row_unclamped(z),
        );
        let (ix, u) = self.cell_and_frac(x, self.frame.origin[0], kx, self.max_x);
        let (iz, v) = self.cell_and_frac(z, self.frame.origin[1], kz, self.max_z);
        let stored = |c: usize| if self.frame.mirror_x { self.max_x - c } else { c };
        let h00 = self.sample(stored(ix), iz);
        let h10 = self.sample(stored(ix + 1), iz);
        let h01 = self.sample(stored(ix), iz + 1);
        let h11 = self.sample(stored(ix + 1), iz + 1);
        let first = |a: f32, b: f32| match tie {
            DiagonalTie::First => a <= b,
            DiagonalTie::Second => a < b,
        };
        // The triangle's height (as `form` evaluates it) and the plane's rise per lattice step along u and
        // v (the table in `TriangleForm`'s docs).
        let corner = |c: f32, du: f32, dv: f32, uc: bool, vc: bool| {
            let a = if uc { u - 1.0 } else { u };
            let b = if vc { v - 1.0 } else { v };
            (c + du * a) + dv * b
        };
        let (h, du, dv) = match (diagonal.rising(ix, iz), form) {
            (true, f) if first(v, u) => {
                let (du, dv) = (h10 - h00, h11 - h10);
                let h = match f {
                    TriangleForm::Barycentric => h00 * (1.0 - u) + h10 * (u - v) + h11 * v,
                    TriangleForm::Corner => corner(h10, du, dv, true, false),
                    TriangleForm::Origin => (h00 + u * du) + v * dv,
                };
                (h, du, dv)
            }
            (true, f) => {
                let (du, dv) = (h11 - h01, h01 - h00);
                let h = match f {
                    TriangleForm::Barycentric => h00 * (1.0 - v) + h01 * (v - u) + h11 * u,
                    TriangleForm::Corner => corner(h01, du, dv, false, true),
                    TriangleForm::Origin => (h00 + u * du) + v * dv,
                };
                (h, du, dv)
            }
            (false, f) if first(u + v, 1.0) => {
                let (du, dv) = (h10 - h00, h01 - h00);
                let h = match f {
                    TriangleForm::Barycentric => h00 * ((1.0 - u) - v) + h10 * u + h01 * v,
                    TriangleForm::Corner => corner(h00, du, dv, false, false),
                    TriangleForm::Origin => (h00 + u * du) + v * dv,
                };
                (h, du, dv)
            }
            (false, f) => {
                let (du, dv) = (h11 - h01, h11 - h10);
                let h = match f {
                    TriangleForm::Barycentric => h11 * ((u + v) - 1.0) + h10 * (1.0 - v) + h01 * (1.0 - u),
                    TriangleForm::Corner | TriangleForm::Origin => corner(h11, du, dv, true, true),
                };
                (h, du, dv)
            }
        };
        let s = self.frame.spacing;
        // Off the grid along an axis under Clamp, the surface is the edge line: flat along that axis.
        let off = |k: f32, max: usize| self.edge_rule.is_clamp() && (k < 0.0 || k > max as f32);
        let gx = if off(kx, self.max_x) { 0.0 } else { du / s };
        let gz = if off(kz, self.max_z) { 0.0 } else { dv / s };
        (h, [gx, gz])
    }

    /// The slope `(d/dx, d/dz)` of the grid alone: the triangle's own on two-triangle grids, the custom
    /// slope on custom ones, else central differences of [`HeightGrid::base_height`] one sample apart.
    #[must_use]
    pub fn base_gradient(&self, x: f32, z: f32) -> [f32; 2] {
        if let Some(g) = self.own_slope(x, z) {
            return g;
        }
        let s = self.frame.spacing;
        let gx = (self.base_height(x + s, z) - self.base_height(x - s, z)) / (2.0 * s);
        let gz = (self.base_height(x, z + s) - self.base_height(x, z - s)) / (2.0 * s);
        [gx, gz]
    }

    /// The slope of a two-triangle or custom grid, which carry their own.
    fn own_slope(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        if let Some(rule) = self.triangle_rule() {
            return Some(self.triangle(x, z, rule).1);
        }
        self.custom().map(|c| (c.gradient)(self, x, z))
    }

    /// The slope with `field` included: on two-triangle and custom grids their own slope plus the field's
    /// ([`DisplacementField::gradient`] one sample apart; `+ 0` without a field, so a `-0` slope reads
    /// `+0`), else central differences of [`HeightGrid::height_with`] one sample apart.
    #[must_use]
    pub fn gradient_with(&self, x: f32, z: f32, field: Option<&DisplacementField>) -> [f32; 2] {
        let s = self.frame.spacing;
        if let Some([gx, gz]) = self.own_slope(x, z) {
            let [wx, wz] = field.map_or([0.0, 0.0], |f| f.gradient(x, z, s));
            return [gx + wx, gz + wz];
        }
        let gx = (self.height_with(x + s, z, field) - self.height_with(x - s, z, field)) / (2.0 * s);
        let gz = (self.height_with(x, z + s, field) - self.height_with(x, z - s, field)) / (2.0 * s);
        [gx, gz]
    }

    /// The slope under a footprint at `(x, z)`, `(d/dx, d/dz)`: the gradient of the uniform cubic
    /// B-spline through the 4 x 4 samples around the point (module docs), edges clamped, read on the
    /// bilinear lattice whatever the interpolation.
    #[must_use]
    pub fn footprint_gradient(&self, x: f32, z: f32) -> [f32; 2] {
        let (fx, fz) = (self.column(x), self.row(z));
        let (ix, iz) = (fx as usize, fz as usize);
        let (tx, tz) = (fx - ix as f32, fz - iz as f32);
        let (weight_x, slope_x) = (bspline(tx), bspline_slope(tx));
        let (weight_z, slope_z) = (bspline(tz), bspline_slope(tz));
        let (mut dfx, mut dfz) = (0.0, 0.0);
        for j in 0..4 {
            let sz = (iz + j).saturating_sub(1).min(self.max_z);
            for i in 0..4 {
                let sx = (ix + i).saturating_sub(1).min(self.max_x);
                let h = self.sample(sx, sz);
                dfx += slope_x[i] * weight_z[j] * h;
                dfz += weight_x[i] * slope_z[j] * h;
            }
        }
        let s = self.frame.spacing;
        // A mirrored column runs against world x, so its derivative changes sign.
        let gx = if self.frame.mirror_x { -dfx / s } else { dfx / s };
        [gx, dfz / s]
    }

    /// [`HeightGrid::footprint_gradient`] plus `field`'s slope one sample apart (unchanged for `None`).
    #[must_use]
    pub fn footprint_gradient_with(&self, x: f32, z: f32, field: Option<&DisplacementField>) -> [f32; 2] {
        let [gx, gz] = self.footprint_gradient(x, z);
        match field {
            None => [gx, gz],
            Some(f) => {
                let [wx, wz] = f.gradient(x, z, self.frame.spacing);
                [gx + wx, gz + wz]
            }
        }
    }
}

/// The unit surface normal `[x, y, z]` of a ground with slope `gradient` (`(dh/dx, dh/dz)`).
#[must_use]
pub fn normal(gradient: [f32; 2]) -> [f32; 3] {
    let length = DetMath::sqrt(
        &PortableTrig,
        1.0 + gradient[0] * gradient[0] + gradient[1] * gradient[1],
    );
    if !length.is_finite() && gradient.iter().all(|g| g.is_finite()) {
        // The squares overflow in `f32`; in `f64` they cannot.
        let g = gradient.map(f64::from);
        let length = PortableTrig.sqrt_f64(1.0 + g[0] * g[0] + g[1] * g[1]);
        return [-g[0] / length, 1.0 / length, -g[1] / length].map(|x| x as f32);
    }
    let inv = 1.0 / length;
    [-gradient[0] * inv, inv, -gradient[1] * inv]
}

/// The four uniform cubic B-spline weights at `t` in `[0, 1)` (samples -1, 0, 1, 2).
fn bspline(t: f32) -> [f32; 4] {
    let u = 1.0 - t;
    let (t2, t3) = (t * t, t * t * t);
    [
        u * u * u / 6.0,
        (3.0 * t3 - 6.0 * t2 + 4.0) / 6.0,
        (-3.0 * t3 + 3.0 * t2 + 3.0 * t + 1.0) / 6.0,
        t3 / 6.0,
    ]
}

/// The derivatives of [`bspline`]'s weights with respect to `t`.
fn bspline_slope(t: f32) -> [f32; 4] {
    let u = 1.0 - t;
    [
        -0.5 * u * u,
        0.5 * (3.0 * t * t - 4.0 * t),
        0.5 * (-3.0 * t * t + 2.0 * t + 1.0),
        0.5 * t * t,
    ]
}

impl TerrainHeight for HeightGrid {
    fn height(&self, x: f32, z: f32) -> Option<f32> {
        self.sample_checked(x, z)
    }

    fn base_height(&self, x: f32, z: f32) -> Option<f32> {
        self.sample_checked(x, z)
    }

    fn gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        if !self.contains_ground(x, z) {
            return None;
        }
        Some(self.gradient_with(x, z, None))
    }

    fn footprint_gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        Some(HeightGrid::footprint_gradient(self, x, z))
    }

    fn above_run(&self, p0: [f32; 3], d: [f32; 3], i: usize, j: usize, steps: usize) -> bool {
        HeightGrid::above_run(self, p0, d, i, j, steps)
    }
}

/// Bit of the convention byte that marks an extension block after it. Grids that use only default
/// extensions never set it, so their bytes match frames written before the extensions existed.
const GRID_EXTENSION_BIT: u8 = 0x80;

/// The leading fields a [`HeightGrid`] and a height field snapshot share.
pub(crate) struct GridHead {
    /// Sample frame.
    pub(crate) frame: GridFrame,
    /// How a coordinate picks its cell.
    pub(crate) cell_rule: CellRule,
    /// Which samples the peak margin scales with.
    pub(crate) margin: PeakMargin,
    /// Margin factor on the negative side of the world origin.
    pub(crate) negative_side_scale: f32,
}

/// Encode the frame, then the scale operation, cell rule and peak margin when any is not default.
pub(crate) fn save_grid_head(grid: &HeightGrid, w: &mut DetWriter) {
    let f = &grid.frame;
    w.f32(f.origin[0]);
    w.f32(f.origin[1]);
    w.f32(f.spacing);
    w.bool(f.mirror_x);
    w.f32(f.height_scale.value());
    let convention = match f.convention {
        GridConvention::SpanNMinus1 => 0,
        GridConvention::SpanN => 1,
    };
    let divides = matches!(f.height_scale, Scale::Div(_));
    let extended = divides
        || grid.cell_rule != CellRule::Floor
        || grid.bound.margin != PeakMargin::TopAndLowest
        || grid.bound.negative_side_scale != 1.0;
    if !extended {
        w.u8(convention);
        return;
    }
    w.u8(convention | GRID_EXTENSION_BIT);
    w.u8(u8::from(divides));
    w.u8(match grid.cell_rule {
        CellRule::Floor => 0,
        CellRule::TruncateWorld => 1,
    });
    w.u8(match grid.bound.margin {
        PeakMargin::TopAndLowest => 0,
        PeakMargin::TopOnly => 1,
    });
    w.f32(grid.bound.negative_side_scale);
}

/// Decode what [`save_grid_head`] writes. `extensions` is false for version 2 frames, which have no
/// extension block.
pub(crate) fn load_grid_head(r: &mut DetReader<'_>, extensions: bool) -> Result<GridHead, DetStateError> {
    let origin = [r.f32()?, r.f32()?];
    let spacing = r.f32()?;
    let mirror_x = r.bool()?;
    let scale = r.f32()?;
    let tag = r.u8()?;
    let extended = extensions && tag & GRID_EXTENSION_BIT != 0;
    let convention = match if extended { tag & !GRID_EXTENSION_BIT } else { tag } {
        0 => GridConvention::SpanNMinus1,
        1 => GridConvention::SpanN,
        _ => return Err(DetStateError::bad_value(format_args!("grid convention {tag}"))),
    };
    let mut head = GridHead {
        frame: GridFrame {
            origin,
            spacing,
            mirror_x,
            height_scale: Scale::Mul(scale),
            convention,
        },
        cell_rule: CellRule::Floor,
        margin: PeakMargin::TopAndLowest,
        negative_side_scale: 1.0,
    };
    if !extended {
        return Ok(head);
    }
    let divides = match r.u8()? {
        0 => false,
        1 => true,
        v => return Err(DetStateError::bad_value(format_args!("grid scale op {v}"))),
    };
    if divides {
        head.frame.height_scale = Scale::Div(scale);
    }
    head.cell_rule = match r.u8()? {
        0 => CellRule::Floor,
        1 => CellRule::TruncateWorld,
        v => return Err(DetStateError::bad_value(format_args!("grid cell rule {v}"))),
    };
    head.margin = match r.u8()? {
        0 => PeakMargin::TopAndLowest,
        1 => PeakMargin::TopOnly,
        v => return Err(DetStateError::bad_value(format_args!("grid peak margin {v}"))),
    };
    head.negative_side_scale = r.f32()?;
    if !divides
        && head.cell_rule == CellRule::Floor
        && head.margin == PeakMargin::TopAndLowest
        && head.negative_side_scale == 1.0
    {
        return Err(DetStateError::bad_value(
            "grid extension block holds only defaults",
        ));
    }
    Ok(head)
}

/// Encode a [`HeightInterp`] into `w` (v3 layout: tag 2 writes key + `within_cell`).
pub(crate) fn save_interp(interp: HeightInterp, w: &mut DetWriter) {
    match interp {
        HeightInterp::Bilinear => w.u8(0),
        HeightInterp::TwoTriangle { diagonal, tie, form } => {
            w.u8(1);
            w.u8(diagonal as u8);
            w.u8(tie as u8);
            w.u8(form as u8);
        }
        HeightInterp::Custom(c) => {
            w.u8(2);
            w.u64(c.key);
            w.bool(c.within_cell);
        }
        HeightInterp::BilinearDiff => w.u8(3),
    }
}

/// Decode a built-in two-triangle [`HeightInterp`] payload after tag 1.
///
/// `extensions` admits [`TriangleForm::Origin`], which version 2 frames never carried.
fn load_two_triangle(r: &mut DetReader<'_>, extensions: bool) -> Result<HeightInterp, DetStateError> {
    let diagonal = match r.u8()? {
        0 => Diagonal::Rising,
        1 => Diagonal::Falling,
        2 => Diagonal::CheckerRising,
        3 => Diagonal::CheckerFalling,
        v => return Err(DetStateError::bad_value(format_args!("grid diagonal {v}"))),
    };
    let tie = match r.u8()? {
        0 => DiagonalTie::First,
        1 => DiagonalTie::Second,
        v => return Err(DetStateError::bad_value(format_args!("grid tie {v}"))),
    };
    let form = match r.u8()? {
        0 => TriangleForm::Barycentric,
        1 => TriangleForm::Corner,
        2 if extensions => TriangleForm::Origin,
        v => return Err(DetStateError::bad_value(format_args!("grid form {v}"))),
    };
    Ok(HeightInterp::TwoTriangle { diagonal, tie, form })
}

/// Decode a v3 [`HeightInterp`], resolving tag 2 through `resolver`.
pub(crate) fn load_interp_with_hooks<R: HeightHookResolver + ?Sized>(
    r: &mut DetReader<'_>,
    resolver: &R,
) -> Result<HeightInterp, DetStateError> {
    match r.u8()? {
        0 => Ok(HeightInterp::Bilinear),
        1 => load_two_triangle(r, true),
        2 => {
            let key = r.u64()?;
            let within_cell = r.bool()?;
            let hook = resolver.interp(key).ok_or_else(|| {
                DetStateError::bad_value(format_args!("unknown custom height interp key {key:#018x}"))
            })?;
            if hook.key != key {
                return Err(DetStateError::bad_value(format_args!(
                    "custom height interp resolver key mismatch: requested {key:#018x}, got {:#018x}",
                    hook.key
                )));
            }
            if hook.within_cell != within_cell {
                return Err(DetStateError::bad_value(format_args!(
                    "custom height interp key {key:#018x} within_cell mismatch (snapshot {within_cell}, registered {})",
                    hook.within_cell
                )));
            }
            Ok(HeightInterp::Custom(hook))
        }
        3 => Ok(HeightInterp::BilinearDiff),
        v => Err(DetStateError::bad_value(format_args!("grid interp {v}"))),
    }
}

/// Decode a v2 [`HeightInterp`], rejecting unkeyed custom tag 2 with a clear error.
pub(crate) fn load_interp_v2(r: &mut DetReader<'_>) -> Result<HeightInterp, DetStateError> {
    match r.u8()? {
        0 => Ok(HeightInterp::Bilinear),
        1 => load_two_triangle(r, false),
        2 => Err(DetStateError::bad_value(
            "v2 height grid snapshot has unkeyed custom height interp (tag 2); re-save with v3 keyed hooks",
        )),
        3 => Ok(HeightInterp::BilinearDiff),
        v => Err(DetStateError::bad_value(format_args!("grid interp {v}"))),
    }
}

/// Encode an [`EdgeRule`] into `w` (v3 layout: tag 3 writes key).
pub(crate) fn save_edge_rule(rule: EdgeRule, w: &mut DetWriter) {
    match rule {
        EdgeRule::Clamp => w.u8(0),
        EdgeRule::NoneOutside => w.u8(1),
        EdgeRule::Wrap => w.u8(2),
        EdgeRule::Custom(f) => {
            w.u8(3);
            w.u64(f.key);
        }
        EdgeRule::Extrapolate => w.u8(4),
    }
}

/// Decode a v3 [`EdgeRule`], resolving tag 3 through `resolver`.
pub(crate) fn load_edge_rule_with_hooks<R: HeightHookResolver + ?Sized>(
    r: &mut DetReader<'_>,
    resolver: &R,
) -> Result<EdgeRule, DetStateError> {
    match r.u8()? {
        0 => Ok(EdgeRule::Clamp),
        1 => Ok(EdgeRule::NoneOutside),
        2 => Ok(EdgeRule::Wrap),
        3 => {
            let key = r.u64()?;
            let hook = resolver.edge_rule(key).ok_or_else(|| {
                DetStateError::bad_value(format_args!("unknown custom edge rule key {key:#018x}"))
            })?;
            if hook.key != key {
                return Err(DetStateError::bad_value(format_args!(
                    "custom edge rule resolver key mismatch: requested {key:#018x}, got {:#018x}",
                    hook.key
                )));
            }
            Ok(EdgeRule::Custom(hook))
        }
        4 => Ok(EdgeRule::Extrapolate),
        v => Err(DetStateError::bad_value(format_args!("grid edge rule {v}"))),
    }
}

/// Decode a v2 [`EdgeRule`], rejecting unkeyed custom tag 3 with a clear error.
pub(crate) fn load_edge_rule_v2(r: &mut DetReader<'_>) -> Result<EdgeRule, DetStateError> {
    match r.u8()? {
        0 => Ok(EdgeRule::Clamp),
        1 => Ok(EdgeRule::NoneOutside),
        2 => Ok(EdgeRule::Wrap),
        3 => Err(DetStateError::bad_value(
            "v2 height grid snapshot has unkeyed custom edge rule (tag 3); re-save with v3 keyed hooks",
        )),
        v => Err(DetStateError::bad_value(format_args!("grid edge rule {v}"))),
    }
}

/// Encode a [`PatchRule`] into `w` (v3 layout: tag 4 writes key).
pub(crate) fn save_patch_rule(rule: PatchRule, w: &mut DetWriter) {
    match rule {
        PatchRule::MinWithGrid => w.u8(0),
        PatchRule::MaxWithGrid => w.u8(1),
        PatchRule::Replace => w.u8(2),
        PatchRule::Add => w.u8(3),
        PatchRule::Custom(f) => {
            w.u8(4);
            w.u64(f.key);
        }
    }
}

/// Decode a v3 [`PatchRule`], resolving tag 4 through `resolver`.
pub(crate) fn load_patch_rule_with_hooks<R: HeightHookResolver + ?Sized>(
    r: &mut DetReader<'_>,
    resolver: &R,
) -> Result<PatchRule, DetStateError> {
    match r.u8()? {
        0 => Ok(PatchRule::MinWithGrid),
        1 => Ok(PatchRule::MaxWithGrid),
        2 => Ok(PatchRule::Replace),
        3 => Ok(PatchRule::Add),
        4 => {
            let key = r.u64()?;
            let hook = resolver.patch_rule(key).ok_or_else(|| {
                DetStateError::bad_value(format_args!("unknown custom patch rule key {key:#018x}"))
            })?;
            if hook.key != key {
                return Err(DetStateError::bad_value(format_args!(
                    "custom patch rule resolver key mismatch: requested {key:#018x}, got {:#018x}",
                    hook.key
                )));
            }
            Ok(PatchRule::Custom(hook))
        }
        v => Err(DetStateError::bad_value(format_args!("grid patch rule {v}"))),
    }
}

/// Decode a v2 [`PatchRule`], rejecting unkeyed custom tag 4 with a clear error.
pub(crate) fn load_patch_rule_v2(r: &mut DetReader<'_>) -> Result<PatchRule, DetStateError> {
    match r.u8()? {
        0 => Ok(PatchRule::MinWithGrid),
        1 => Ok(PatchRule::MaxWithGrid),
        2 => Ok(PatchRule::Replace),
        3 => Ok(PatchRule::Add),
        4 => Err(DetStateError::bad_value(
            "v2 height grid snapshot has unkeyed custom patch rule (tag 4); re-save with v3 keyed hooks",
        )),
        v => Err(DetStateError::bad_value(format_args!("grid patch rule {v}"))),
    }
}

/// Persistent grid hash: folds frame, interpolation, edge rule, samples, hole mask and patches;
/// custom hooks fold their stable `u64` key (and `within_cell` for [`CustomInterp`]); derived
/// [`Peaks`] are never hashed.
impl StateHash for HeightGrid {
    fn hash_into(&self, mix: &mut Mix) {
        let f = &self.frame;
        mix.f32(f.origin[0]);
        mix.f32(f.origin[1]);
        mix.f32(f.spacing);
        mix.u64(u64::from(f.mirror_x));
        mix.f32(f.height_scale.value());
        mix.u64(match f.convention {
            GridConvention::SpanNMinus1 => 0,
            GridConvention::SpanN => 1,
        });
        match self.interp {
            HeightInterp::Bilinear => mix.u64(0),
            HeightInterp::TwoTriangle { diagonal, tie, form } => {
                mix.u64(1);
                mix.u64(diagonal as u64);
                mix.u64(tie as u64);
                mix.u64(form as u64);
            }
            HeightInterp::Custom(c) => {
                mix.u64(2);
                mix.u64(c.key);
                mix.u64(u64::from(c.within_cell));
            }
            HeightInterp::BilinearDiff => mix.u64(3),
        }
        match self.edge_rule {
            EdgeRule::Clamp => mix.u64(0),
            EdgeRule::NoneOutside => mix.u64(1),
            EdgeRule::Wrap => mix.u64(2),
            EdgeRule::Custom(f) => {
                mix.u64(3);
                mix.u64(f.key);
            }
            EdgeRule::Extrapolate => mix.u64(4),
        }
        mix.u64(self.cols as u64);
        mix.u64(self.rows as u64);
        self.samples.hash_into(mix);
        self.cell_holes.hash_into(mix);
        mix.u64(self.patches.len() as u64);
        for p in &self.patches {
            p.hash_into(mix);
        }
        match self.patch_rule {
            PatchRule::MinWithGrid => mix.u64(0),
            PatchRule::MaxWithGrid => mix.u64(1),
            PatchRule::Replace => mix.u64(2),
            PatchRule::Add => mix.u64(3),
            PatchRule::Custom(f) => {
                mix.u64(4);
                mix.u64(f.key);
            }
        }
        mix.u64(self.bound.tile_cells as u64);
        mix.u64(self.bound.pad_cells as u64);
        mix.f32(self.bound.relative);
        mix.f32(self.bound.absolute);
        // Domain-tagged extensions folded only when non-default so existing default hashes stay
        // bit-identical while non-default configurations hash distinctly.
        if matches!(f.height_scale, Scale::Div(_)) {
            mix.u64(u64::from_le_bytes(*b"HGDIVSCL"));
        }
        if self.cell_rule != CellRule::Floor {
            mix.u64(u64::from_le_bytes(*b"HGCELLRL"));
            mix.u64(self.cell_rule as u64);
        }
        if self.bound.margin != PeakMargin::TopAndLowest {
            mix.u64(u64::from_le_bytes(*b"HGPKMRGN"));
            mix.u64(self.bound.margin as u64);
        }
        if self.bound.negative_side_scale != 1.0 {
            mix.u64(u64::from_le_bytes(*b"HGPKNGSC"));
            mix.f32(self.bound.negative_side_scale);
        }
    }
}

impl HeightGrid {
    /// Decode a v3 [`HeightGrid`] body, resolving any custom interpolation, edge-rule or
    /// patch-rule hook through `resolver` (ADR-15910).
    ///
    /// # Errors
    ///
    /// Returns [`DetStateError::BadValue`] when a custom hook key is missing from `resolver`,
    /// disagrees with the returned hook's key or `within_cell` flag, or any grid invariant fails.
    pub fn load_with_hooks<R: HeightHookResolver + ?Sized>(
        r: &mut DetReader<'_>,
        resolver: &R,
    ) -> Result<Self, DetStateError> {
        Self::load_body(
            r,
            true,
            |r| load_interp_with_hooks(r, resolver),
            |r| load_edge_rule_with_hooks(r, resolver),
            |r| load_patch_rule_with_hooks(r, resolver),
        )
    }

    /// Decode a v2 [`HeightGrid`] body (built-in hooks only; v2 unkeyed custom tags fail with a
    /// clear `bad_value` error).
    pub(crate) fn load_v2(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_body(r, false, load_interp_v2, load_edge_rule_v2, load_patch_rule_v2)
    }

    fn load_body(
        r: &mut DetReader<'_>,
        extensions: bool,
        read_interp: impl FnOnce(&mut DetReader<'_>) -> Result<HeightInterp, DetStateError>,
        read_edge: impl FnOnce(&mut DetReader<'_>) -> Result<EdgeRule, DetStateError>,
        read_patch: impl FnOnce(&mut DetReader<'_>) -> Result<PatchRule, DetStateError>,
    ) -> Result<Self, DetStateError> {
        let head = load_grid_head(r, extensions)?;
        let interp = read_interp(r)?;
        let edge_rule = read_edge(r)?;
        let pb = PeakBound {
            tile_cells: r.u32()? as usize,
            pad_cells: r.u32()? as usize,
            relative: r.f32()?,
            absolute: r.f32()?,
            margin: head.margin,
            negative_side_scale: head.negative_side_scale,
        };
        let cols = r.u32()? as usize;
        let rows = r.u32()? as usize;
        let count = cols
            .checked_mul(rows)
            .ok_or_else(|| DetStateError::bad_value(format_args!("grid size {cols}x{rows}")))?;
        let mut samples = Vec::with_capacity(count.min(4096));
        for _ in 0..count {
            samples.push(r.f32()?);
        }
        let hole_len = r.length()?;
        let mut cell_holes = Vec::with_capacity(hole_len.min(4096));
        for _ in 0..hole_len {
            cell_holes.push(r.u8()?);
        }
        let patch_rule = read_patch(r)?;
        let patch_count = r.length()?;
        let mut patches = Vec::with_capacity(patch_count.min(64));
        for _ in 0..patch_count {
            patches.push(HeightPatch::load(r)?);
        }
        let grid = HeightGrid::new(head.frame, interp, cols, rows, samples)
            .map_err(|e| DetStateError::bad_value(format_args!("height grid: {e}")))?
            .with_peak_bound(pb)
            .with_edge_rule(edge_rule)
            .with_cell_rule(head.cell_rule)
            .with_hole_mask(cell_holes)
            .map_err(|e| DetStateError::bad_value(format_args!("height grid holes: {e}")))?
            .with_patches(patches, patch_rule);
        Ok(grid)
    }

    /// Restore a framed [`HeightGrid`] snapshot under [`DetReadLimits::DEFAULT`], resolving any
    /// v3 custom hooks through `resolver` (ADR-15910).
    ///
    /// Also accepts v2 snapshots whose rules are built-in, while rejecting v2 unkeyed custom tags
    /// with a clear [`DetStateError::BadValue`] error and versions below
    /// [`MIN_HEIGHT_GRID_SNAPSHOT_VERSION`] with [`DetStateError::BadVersion`].
    pub fn restore_with_hooks<R: HeightHookResolver + ?Sized>(
        bytes: &[u8],
        resolver: &R,
    ) -> Result<(u64, Self), DetStateError> {
        Self::restore_with_hooks_with_limits(bytes, DetReadLimits::DEFAULT, resolver)
    }

    /// [`HeightGrid::restore_with_hooks`] with explicit [`DetReadLimits`].
    pub fn restore_with_hooks_with_limits<R: HeightHookResolver + ?Sized>(
        bytes: &[u8],
        limits: DetReadLimits,
        resolver: &R,
    ) -> Result<(u64, Self), DetStateError> {
        let _span = tracing::trace_span!("height_grid.restore_with_hooks", len = bytes.len()).entered();
        let (tick, version, mut body) = state::open_frame_upto(
            bytes,
            limits,
            SnapshotKind::State,
            <Self as DetState>::STATE_TAG,
            HEIGHT_GRID_SNAPSHOT_VERSION,
        )?;
        let grid = if version == HEIGHT_GRID_SNAPSHOT_VERSION {
            Self::load_with_hooks(&mut body, resolver)?
        } else if version >= MIN_HEIGHT_GRID_SNAPSHOT_VERSION {
            Self::load_v2(&mut body)?
        } else {
            return Err(DetStateError::BadVersion {
                found: version,
                expected: HEIGHT_GRID_SNAPSHOT_VERSION,
            });
        };
        body.finish()?;
        Ok((tick, grid))
    }
}

/// Migrate a framed [`HeightGrid`] snapshot to [`HEIGHT_GRID_SNAPSHOT_VERSION`] at the same tick
/// (ADR-15910).
///
/// Current-version frames pass through unchanged after frame header and checksum validation
/// (including frames with custom hooks, without requiring a resolver). Version 2 frames using
/// built-in rules are re-framed as version 3; version 2 frames carrying old unkeyed custom tags
/// (2/3/4) are rejected with [`DetStateError::BadValue`]. Older versions return
/// [`DetStateError::BadVersion`].
pub fn upgrade_height_grid_snapshot(bytes: &[u8]) -> Result<Vec<u8>, DetStateError> {
    upgrade_height_grid_snapshot_with_limits(bytes, DetReadLimits::DEFAULT)
}

/// [`upgrade_height_grid_snapshot`] with explicit [`DetReadLimits`].
pub fn upgrade_height_grid_snapshot_with_limits(
    bytes: &[u8],
    limits: DetReadLimits,
) -> Result<Vec<u8>, DetStateError> {
    let _span = tracing::trace_span!("height_grid.upgrade_snapshot", len = bytes.len()).entered();
    let (tick, version, mut body) = state::open_frame_upto(
        bytes,
        limits,
        SnapshotKind::State,
        <HeightGrid as DetState>::STATE_TAG,
        HEIGHT_GRID_SNAPSHOT_VERSION,
    )?;
    if version == HEIGHT_GRID_SNAPSHOT_VERSION {
        return Ok(bytes.to_vec());
    }
    if version < MIN_HEIGHT_GRID_SNAPSHOT_VERSION {
        return Err(DetStateError::BadVersion {
            found: version,
            expected: HEIGHT_GRID_SNAPSHOT_VERSION,
        });
    }
    let grid = HeightGrid::load_v2(&mut body)?;
    body.finish()?;
    state::snapshot(&grid, tick)
}

impl DetState for HeightGrid {
    const STATE_TAG: [u8; 8] = *b"hgrid001";
    const STATE_VERSION: u32 = HEIGHT_GRID_SNAPSHOT_VERSION;

    fn save(&self, w: &mut DetWriter) {
        save_grid_head(self, w);
        save_interp(self.interp, w);
        save_edge_rule(self.edge_rule, w);
        w.u32(self.bound.tile_cells as u32);
        w.u32(self.bound.pad_cells as u32);
        w.f32(self.bound.relative);
        w.f32(self.bound.absolute);
        w.u32(self.cols as u32);
        w.u32(self.rows as u32);
        for &s in &self.samples {
            w.f32(s);
        }
        w.length(self.cell_holes.len());
        w.raw(&self.cell_holes);
        save_patch_rule(self.patch_rule, w);
        w.length(self.patches.len());
        for p in &self.patches {
            p.save(w);
        }
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_with_hooks(r, &NoHeightHooks)
    }
}

/// A [`HeightGrid`] with a [`DisplacementField`] over it: the ground a sim reads while waves run.
#[derive(Clone, Copy, Debug)]
pub struct DisplacedGrid<'a> {
    /// The grid.
    pub grid: &'a HeightGrid,
    /// The displacement added to it.
    pub field: &'a DisplacementField,
}

impl DisplacedGrid<'_> {
    /// How fast the ground at `(x, z)` rises on the field's tick, m/s ([`DisplacementField::rise_rate`]).
    #[must_use]
    pub fn rise_rate(&self, x: f32, z: f32) -> f32 {
        self.field.rise_rate(x, z)
    }

    /// [`HeightGrid::footprint_gradient_with`] the field.
    #[must_use]
    pub fn footprint_gradient(&self, x: f32, z: f32) -> [f32; 2] {
        self.grid.footprint_gradient_with(x, z, Some(self.field))
    }
}

impl TerrainHeight for DisplacedGrid<'_> {
    fn height(&self, x: f32, z: f32) -> Option<f32> {
        if !self.grid.contains_ground(x, z) {
            return None;
        }
        Some(self.grid.height_with(x, z, Some(self.field)))
    }

    fn base_height(&self, x: f32, z: f32) -> Option<f32> {
        self.grid.sample_checked(x, z)
    }

    fn gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        if !self.grid.contains_ground(x, z) {
            return None;
        }
        Some(self.grid.gradient_with(x, z, Some(self.field)))
    }

    fn footprint_gradient(&self, x: f32, z: f32) -> Option<[f32; 2]> {
        Some(DisplacedGrid::footprint_gradient(self, x, z))
    }

    /// The peak tiles bound only the undisplaced samples, so a run is skipped only while no wave is in
    /// the field.
    fn above_run(&self, p0: [f32; 3], d: [f32; 3], i: usize, j: usize, steps: usize) -> bool {
        !self.displaced() && self.grid.above_run(p0, d, i, j, steps)
    }

    fn displaced(&self) -> bool {
        !self.field.waves().is_empty()
    }
}

#[cfg(test)]
mod peak_rect_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn rebuild_peaks_rect_updates_truncate_world_neg_max() {
        let frame = GridFrame {
            origin: [-10.0, -10.0],
            spacing: 1.0,
            ..GridFrame::default()
        };
        let mut grid = HeightGrid::new(frame, HeightInterp::Bilinear, 16, 16, vec![0.0; 256])
            .unwrap()
            .with_cell_rule(CellRule::TruncateWorld);
        grid.set_raw_sample(2, 2, 100.0);
        grid.rebuild_peaks_rect(2, 3, 2, 3);
        let peak = grid.peak_between([-9.5, 0.0, -9.5], [-7.5, 0.0, -7.5]).unwrap();
        assert!(peak >= 100.0, "stale neg_max gave peak={peak}");
    }
}

#[cfg(test)]
mod steep_normal_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    #[test]
    fn normal_of_huge_slope_is_unit_length() {
        let n = crate::geom::height::normal([1.0e20, 0.0]);
        assert!(
            (n[0] + 1.0).abs() < 1e-6 && n[1].abs() < 1e-6 && n[2].abs() < 1e-6,
            "got {n:?}"
        );
    }
}
