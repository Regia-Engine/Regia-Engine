// SPDX-License-Identifier: MPL-2.0
//! Brush sources and stroke modifiers that sit on top of a [`Brush`](super::Brush) stamp:
//!
//! - [`BrushSource`]: what scales the coverage of each sample: the plain shape, an image stamp
//!   (a [`StampMask`] that turns and tiles with the brush) or a pattern (a [`StampMask`] fixed to
//!   world space, so the brush reveals it as it moves).
//! - [`PressureResponse`]: pen pressure scaling the stamp size and/or its strength.
//! - [`FlattenOptions`]: Flatten restricted to raising or lowering, flattening to a sloped plane,
//!   and terrace steps.
//!
//! Everything here is pure math on sample coordinates; the editor applies it per stamp and sends
//! the resulting per-sample coverage and target to the brush worker, so the worker and the brush
//! data stay unchanged.

use std::sync::Arc;

use glam::{IVec2, Vec2};
use regia_core::math::det_sin_cos;
use serde::{Deserialize, Serialize};

/// Largest accepted mask edge, texels (a 4096² mask is 64 MiB of `f32`).
pub const MAX_MASK_SIZE: u32 = 4096;
/// Largest image-stamp tiling: copies of the mask across the brush.
pub const MAX_TILING: f32 = 16.0;
/// Smallest pattern repeat, meters.
pub const MIN_PATTERN_SCALE: f32 = 0.01;
/// Largest pattern repeat, meters.
pub const MAX_PATTERN_SCALE: f32 = 65_536.0;
/// Largest terrace step, meters.
pub const MAX_TERRACE_STEP: f32 = 10_000.0;

/// The channel of an image a [`StampMask`] reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaskChannel {
    /// Rec. 709 luma of the color channels.
    #[default]
    Luminance,
    /// The red channel.
    Red,
    /// The green channel.
    Green,
    /// The blue channel.
    Blue,
    /// The alpha channel.
    Alpha,
}

impl MaskChannel {
    /// Every channel, in UI order.
    pub const ALL: [MaskChannel; 5] = [
        MaskChannel::Luminance,
        MaskChannel::Red,
        MaskChannel::Green,
        MaskChannel::Blue,
        MaskChannel::Alpha,
    ];

    /// Short lower-case name (`"luminance"`, `"red"`, `"green"`, `"blue"`, `"alpha"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            MaskChannel::Luminance => "luminance",
            MaskChannel::Red => "red",
            MaskChannel::Green => "green",
            MaskChannel::Blue => "blue",
            MaskChannel::Alpha => "alpha",
        }
    }

    /// The channel called `name` (as [`Self::name`] prints it).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }

    /// This channel of one RGBA8 texel, `0..=1`.
    #[must_use]
    pub fn read(self, texel: [u8; 4]) -> f32 {
        let [r, g, b, a] = texel.map(|c| f32::from(c) / 255.0);
        match self {
            MaskChannel::Luminance => (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 1.0),
            MaskChannel::Red => r,
            MaskChannel::Green => g,
            MaskChannel::Blue => b,
            MaskChannel::Alpha => a,
        }
    }
}

/// A single-channel `0..=1` grid the brush reads its per-sample weight from (row-major, row 0 at
/// the mask's top, which maps to the brush's -Z side).
#[derive(Clone, Debug, PartialEq)]
pub struct StampMask {
    width: u32,
    height: u32,
    data: Arc<[f32]>,
}

impl StampMask {
    /// A mask of `width × height` values (clamped to `0..=1`; non-finite values read as 0).
    /// `None` for an empty mask, one larger than [`MAX_MASK_SIZE`] or a length mismatch.
    #[must_use]
    pub fn new(width: u32, height: u32, data: Vec<f32>) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_MASK_SIZE || height > MAX_MASK_SIZE {
            return None;
        }
        if data.len() != width as usize * height as usize {
            return None;
        }
        let data: Vec<f32> = data
            .into_iter()
            .map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 })
            .collect();
        Some(Self {
            width,
            height,
            data: data.into(),
        })
    }

    /// The `channel` of an RGBA8 image (`rgba.len() == width · height · 4`).
    #[must_use]
    pub fn from_rgba8(width: u32, height: u32, rgba: &[u8], channel: MaskChannel) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_MASK_SIZE || height > MAX_MASK_SIZE {
            return None;
        }
        if rgba.len() != width as usize * height as usize * 4 {
            return None;
        }
        let data = rgba.as_chunks::<4>().0.iter().map(|t| channel.read(*t)).collect();
        Self::new(width, height, data)
    }

    /// Mask size, texels.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn texel(&self, x: i64, y: i64, wrap: bool) -> f32 {
        let (w, h) = (i64::from(self.width), i64::from(self.height));
        let (x, y) = if wrap {
            (x.rem_euclid(w), y.rem_euclid(h))
        } else if x < 0 || y < 0 || x >= w || y >= h {
            return 0.0;
        } else {
            (x, y)
        };
        self.data.get((y * w + x) as usize).copied().unwrap_or(0.0)
    }

    /// Bilinear read at `uv` (`0..1` spans the mask once). With `wrap` the mask repeats;
    /// without it everything outside reads 0.
    #[must_use]
    pub fn sample(&self, uv: Vec2, wrap: bool) -> f32 {
        if !uv.is_finite() {
            return 0.0;
        }
        let uv = if wrap {
            Vec2::new(uv.x.rem_euclid(1.0), uv.y.rem_euclid(1.0))
        } else if uv.x < -1.0 || uv.y < -1.0 || uv.x > 2.0 || uv.y > 2.0 {
            return 0.0;
        } else {
            uv
        };
        let (w, h) = (self.width as f32, self.height as f32);
        let (mut x, mut y) = (uv.x * w - 0.5, uv.y * h - 0.5);
        if wrap {
            // Reduced first so the texel indices below stay small for any finite `uv`.
            x = x.rem_euclid(w);
            y = y.rem_euclid(h);
        }
        if !wrap && (x < -1.0 || y < -1.0 || x > w || y > h) {
            return 0.0;
        }
        let (fx, fy) = (x.floor(), y.floor());
        let (tx, ty) = (x - fx, y - fy);
        // The floor of a finite, range-checked or wrapped coordinate fits an i64.
        let (ix, iy) = (fx as i64, fy as i64);
        let a = self.texel(ix, iy, wrap);
        let b = self.texel(ix + 1, iy, wrap);
        let c = self.texel(ix, iy + 1, wrap);
        let d = self.texel(ix + 1, iy + 1, wrap);
        let top = a + (b - a) * tx;
        let bottom = c + (d - c) * tx;
        top + (bottom - top) * ty
    }
}

/// How a brush source places its mask.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrushSourceKind {
    /// The brush shape and falloff alone.
    #[default]
    Shape,
    /// An image stamp: the mask fills the brush, turns with `rotation` and repeats `tiling` times.
    Image,
    /// A pattern fixed to world space: the mask repeats every `pattern_scale` meters and the
    /// brush reveals it.
    Pattern,
}

impl BrushSourceKind {
    /// Every kind, in UI order.
    pub const ALL: [BrushSourceKind; 3] = [
        BrushSourceKind::Shape,
        BrushSourceKind::Image,
        BrushSourceKind::Pattern,
    ];

    /// Short lower-case name (`"shape"`, `"image"`, `"pattern"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            BrushSourceKind::Shape => "shape",
            BrushSourceKind::Image => "image",
            BrushSourceKind::Pattern => "pattern",
        }
    }

    /// The kind called `name` (as [`Self::name`] prints it).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// What scales each sample's coverage under the brush.
#[derive(Clone, Debug, PartialEq)]
pub struct BrushSource {
    /// How the mask is placed.
    pub kind: BrushSourceKind,
    /// The mask an Image or Pattern source reads; without one those sources act as Shape.
    pub mask: Option<StampMask>,
    /// Mask rotation, degrees clockwise seen from above.
    pub rotation_deg: f32,
    /// Image stamp: copies of the mask across the brush, `1..=`[`MAX_TILING`] (1 = one stamp,
    /// zero outside it; more than 1 repeats it).
    pub tiling: f32,
    /// Pattern: meters per mask repeat in world space.
    pub pattern_scale: f32,
}

impl Default for BrushSource {
    fn default() -> Self {
        Self {
            kind: BrushSourceKind::Shape,
            mask: None,
            rotation_deg: 0.0,
            tiling: 1.0,
            pattern_scale: 8.0,
        }
    }
}

impl BrushSource {
    /// `true` when this source scales coverage (an Image or Pattern kind with a mask).
    #[must_use]
    pub fn is_masked(&self) -> bool {
        self.kind != BrushSourceKind::Shape && self.mask.is_some()
    }

    /// The per-stamp placement of this source (`None` when it does not scale coverage).
    ///
    /// - `center`: the stamp center, sample coordinates.
    /// - `half_extent_m`: half the brush's width, meters (the image stamp spans `2 · half_extent_m`).
    /// - `scale`: meters per sample along columns and rows.
    #[must_use]
    pub fn placement(&self, center: Vec2, half_extent_m: f32, scale: Vec2) -> Option<MaskPlacement<'_>> {
        let mask = self.mask.as_ref().filter(|_| self.is_masked())?;
        let (sin, cos) = det_sin_cos((-self.rotation_deg).to_radians());
        Some(MaskPlacement {
            mask,
            kind: self.kind,
            center,
            scale,
            sin,
            cos,
            span: match self.kind {
                BrushSourceKind::Pattern => self.pattern_scale.clamp(MIN_PATTERN_SCALE, MAX_PATTERN_SCALE),
                _ => (2.0 * half_extent_m).max(1e-3) / self.tiling.clamp(1.0, MAX_TILING),
            },
            wrap: self.kind == BrushSourceKind::Pattern || self.tiling > 1.0,
        })
    }
}

/// One stamp's mask placement ([`BrushSource::placement`]).
#[derive(Clone, Copy, Debug)]
pub struct MaskPlacement<'a> {
    mask: &'a StampMask,
    kind: BrushSourceKind,
    center: Vec2,
    scale: Vec2,
    sin: f32,
    cos: f32,
    span: f32,
    wrap: bool,
}

impl MaskPlacement<'_> {
    /// The mask weight `0..=1` at sample `position`.
    #[must_use]
    pub fn weight(&self, position: IVec2) -> f32 {
        let p = position.as_vec2();
        let meters = match self.kind {
            // World-aligned: the sample's own position on the grid, so the pattern stays put.
            BrushSourceKind::Pattern => p * self.scale,
            _ => (p - self.center) * self.scale,
        };
        let turned = Vec2::new(
            meters.x * self.cos - meters.y * self.sin,
            meters.x * self.sin + meters.y * self.cos,
        );
        let uv = match self.kind {
            BrushSourceKind::Pattern => turned / self.span,
            // Centered: the stamp center is the middle of one mask copy.
            _ => turned / self.span + Vec2::splat(0.5),
        };
        self.mask.sample(uv, self.wrap)
    }
}

/// Which stamp properties pen pressure scales.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressureResponse {
    /// Pressure scales the stamp size.
    pub size: bool,
    /// Pressure scales the stamp strength.
    pub strength: bool,
}

/// Smallest size factor pressure can give (a feather-light touch still draws a dot).
pub const MIN_PRESSURE_SIZE: f32 = 0.05;

impl PressureResponse {
    /// `true` when pressure changes anything.
    #[must_use]
    pub fn is_active(self) -> bool {
        self.size || self.strength
    }

    /// The size factor for `pressure` (`0..=1`; `None` means no pen, full size).
    #[must_use]
    pub fn size_factor(self, pressure: Option<f32>) -> f32 {
        match pressure {
            Some(p) if self.size && p.is_finite() => p.clamp(MIN_PRESSURE_SIZE, 1.0),
            _ => 1.0,
        }
    }

    /// The strength factor for `pressure` (`0..=1`; `None` means no pen, full strength).
    #[must_use]
    pub fn strength_factor(self, pressure: Option<f32>) -> f32 {
        match pressure {
            Some(p) if self.strength && p.is_finite() => p.clamp(0.0, 1.0),
            _ => 1.0,
        }
    }
}

/// Which way Flatten may move a sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlattenDirection {
    /// Raise and lower toward the target.
    #[default]
    Both,
    /// Only raise samples below the target.
    RaiseOnly,
    /// Only lower samples above the target.
    LowerOnly,
}

impl FlattenDirection {
    /// Every direction, in UI order.
    pub const ALL: [FlattenDirection; 3] = [
        FlattenDirection::Both,
        FlattenDirection::RaiseOnly,
        FlattenDirection::LowerOnly,
    ];

    /// Short lower-case name (`"both"`, `"raise_only"`, `"lower_only"`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            FlattenDirection::Both => "both",
            FlattenDirection::RaiseOnly => "raise_only",
            FlattenDirection::LowerOnly => "lower_only",
        }
    }

    /// The direction called `name` (as [`Self::name`] prints it).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.name() == name)
    }
}

/// Flatten's options.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FlattenOptions {
    /// Which way samples may move.
    pub direction: FlattenDirection,
    /// Flatten to the plane tangent to the terrain where the stroke starts, not a level plane.
    pub slope: bool,
    /// Terrace step, meters: each sample is pulled to the nearest step level of the target
    /// plane (levels pass through the target). 0 turns terraces off.
    pub terrace_step: f32,
}

impl FlattenOptions {
    /// `true` when any option differs from a plain level Flatten.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.direction != FlattenDirection::Both || self.slope || self.terrace_step > 0.0
    }
}

/// The target plane of one Flatten stroke, in sample coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlattenPlane {
    /// Where the stroke started, sample coordinates.
    pub origin: Vec2,
    /// Target height at `origin`, meters.
    pub height: f32,
    /// Height change per sample along columns and rows (zero for a level plane).
    pub gradient: Vec2,
}

impl FlattenPlane {
    /// A level plane at `height` through `origin`.
    #[must_use]
    pub fn level(origin: Vec2, height: f32) -> Self {
        Self {
            origin,
            height,
            gradient: Vec2::ZERO,
        }
    }

    /// The plane through `origin` at `height` whose gradient is the central difference of
    /// `height_at` (a reader of the surface at continuous sample coordinates) over `reach`
    /// samples on each side.
    #[must_use]
    pub fn tangent(origin: Vec2, height: f32, reach: f32, height_at: impl Fn(Vec2) -> f32) -> Self {
        let r = if reach.is_finite() { reach.max(1.0) } else { 1.0 };
        let dx = (height_at(origin + Vec2::new(r, 0.0)) - height_at(origin - Vec2::new(r, 0.0))) / (2.0 * r);
        let dz = (height_at(origin + Vec2::new(0.0, r)) - height_at(origin - Vec2::new(0.0, r))) / (2.0 * r);
        let gradient = Vec2::new(dx, dz);
        Self {
            origin,
            height,
            gradient: if gradient.is_finite() {
                gradient
            } else {
                Vec2::ZERO
            },
        }
    }

    /// Plane height at `position` (sample coordinates).
    #[must_use]
    pub fn height_at(&self, position: Vec2) -> f32 {
        self.height + self.gradient.dot(position - self.origin)
    }

    /// The Flatten target for a sample at `position` whose height before the stroke was
    /// `original`, or `None` when `options` keep the sample as it is.
    #[must_use]
    pub fn target(&self, options: &FlattenOptions, position: IVec2, original: f32) -> Option<f32> {
        let plane = self.height_at(position.as_vec2());
        let step = options.terrace_step;
        let target = if step > 0.0 && step.is_finite() {
            let snapped = plane + ((original - plane) / step).round() * step;
            if snapped.is_finite() { snapped } else { original }
        } else {
            plane
        };
        if !target.is_finite() {
            return None;
        }
        match options.direction {
            FlattenDirection::RaiseOnly if target < original => None,
            FlattenDirection::LowerOnly if target > original => None,
            _ => Some(target),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checker() -> StampMask {
        // 2×2: bright top-left and bottom-right.
        StampMask::new(2, 2, vec![1.0, 0.0, 0.0, 1.0]).expect("2x2 mask")
    }

    #[test]
    fn masks_refuse_bad_sizes_and_clamp_values() {
        assert!(StampMask::new(0, 4, vec![]).is_none());
        assert!(StampMask::new(2, 2, vec![0.0; 3]).is_none());
        assert!(StampMask::new(MAX_MASK_SIZE + 1, 1, vec![0.0; MAX_MASK_SIZE as usize + 1]).is_none());
        let m = StampMask::new(1, 2, vec![2.0, f32::NAN]).expect("1x2 mask");
        assert_eq!(m.sample(Vec2::new(0.5, 0.25), false), 1.0);
        assert_eq!(m.sample(Vec2::new(0.5, 0.75), false), 0.0);
    }

    #[test]
    fn rgba_channels_read_the_named_channel() {
        let rgba = [255u8, 128, 0, 64];
        for (channel, want) in [
            (MaskChannel::Red, 1.0),
            (MaskChannel::Green, 128.0 / 255.0),
            (MaskChannel::Blue, 0.0),
            (MaskChannel::Alpha, 64.0 / 255.0),
        ] {
            let m = StampMask::from_rgba8(1, 1, &rgba, channel).expect("1x1 mask");
            assert!(
                (m.sample(Vec2::splat(0.5), false) - want).abs() < 1e-6,
                "{channel:?}"
            );
        }
        let luma = StampMask::from_rgba8(1, 1, &rgba, MaskChannel::Luminance).expect("1x1 mask");
        let want = 0.2126 + 0.7152 * 128.0 / 255.0;
        assert!((luma.sample(Vec2::splat(0.5), false) - want).abs() < 1e-6);
        assert!(StampMask::from_rgba8(2, 1, &rgba, MaskChannel::Red).is_none());
        assert!(StampMask::from_rgba8(u32::MAX, u32::MAX, &[], MaskChannel::Red).is_none());
        for c in MaskChannel::ALL {
            assert_eq!(MaskChannel::from_name(c.name()), Some(c));
        }
    }

    #[test]
    fn sampling_wraps_or_reads_zero_outside() {
        let m = checker();
        assert_eq!(m.sample(Vec2::new(0.25, 0.25), false), 1.0);
        assert_eq!(m.sample(Vec2::new(0.75, 0.25), false), 0.0);
        assert_eq!(m.sample(Vec2::new(1.25, 0.25), true), 1.0);
        assert_eq!(m.sample(Vec2::new(-0.75, 0.25), true), 1.0);
        assert_eq!(m.sample(Vec2::new(3.0, 3.0), false), 0.0);
        assert_eq!(m.sample(Vec2::new(f32::NAN, 0.0), true), 0.0);
        assert!(m.sample(Vec2::splat(f32::MAX), true).is_finite());
        assert_eq!(m.sample(Vec2::splat(f32::MAX), false), 0.0);
    }

    #[test]
    fn an_image_stamp_follows_the_brush_and_turns_with_rotation() {
        let source = BrushSource {
            kind: BrushSourceKind::Image,
            mask: Some(checker()),
            ..BrushSource::default()
        };
        // Brush 4 m wide, 1 m samples, centered at (10, 10): the top-left quarter is bright.
        let p = source
            .placement(Vec2::new(10.0, 10.0), 2.0, Vec2::ONE)
            .expect("masked");
        assert_eq!(p.weight(IVec2::new(9, 9)), 1.0);
        assert_eq!(p.weight(IVec2::new(11, 9)), 0.0);
        // The same offsets from another center read the same mask: the stamp moves with the brush.
        let q = source
            .placement(Vec2::new(30.0, 4.0), 2.0, Vec2::ONE)
            .expect("masked");
        assert_eq!(q.weight(IVec2::new(29, 3)), 1.0);
        assert_eq!(q.weight(IVec2::new(31, 3)), 0.0);
        // A quarter turn moves the bright quarter.
        let turned = BrushSource {
            rotation_deg: 90.0,
            ..source.clone()
        };
        let r = turned
            .placement(Vec2::new(10.0, 10.0), 2.0, Vec2::ONE)
            .expect("masked");
        assert!(r.weight(IVec2::new(9, 9)) < 0.01);
        assert!(r.weight(IVec2::new(11, 9)) > 0.99);
        // Without tiling the stamp ends at its edge; with tiling it repeats.
        assert_eq!(p.weight(IVec2::new(14, 10)), 0.0);
        let tiled = BrushSource {
            tiling: 2.0,
            ..source.clone()
        };
        let t = tiled
            .placement(Vec2::new(10.0, 10.0), 2.0, Vec2::ONE)
            .expect("masked");
        assert_eq!(t.weight(IVec2::new(9, 9)), t.weight(IVec2::new(11, 11)));
        // Shape, or a source with no mask, scales nothing.
        assert!(
            BrushSource::default()
                .placement(Vec2::ZERO, 2.0, Vec2::ONE)
                .is_none()
        );
        let empty = BrushSource {
            kind: BrushSourceKind::Image,
            ..BrushSource::default()
        };
        assert!(empty.placement(Vec2::ZERO, 2.0, Vec2::ONE).is_none());
    }

    #[test]
    fn a_pattern_stays_fixed_to_world_space() {
        let source = BrushSource {
            kind: BrushSourceKind::Pattern,
            mask: Some(checker()),
            pattern_scale: 4.0,
            ..BrushSource::default()
        };
        let a = source
            .placement(Vec2::new(5.0, 5.0), 2.0, Vec2::ONE)
            .expect("masked");
        let b = source
            .placement(Vec2::new(50.0, 70.0), 8.0, Vec2::ONE)
            .expect("masked");
        for pos in [
            IVec2::new(1, 1),
            IVec2::new(3, 1),
            IVec2::new(6, 7),
            IVec2::new(9, 2),
        ] {
            assert_eq!(a.weight(pos), b.weight(pos), "{pos}");
        }
        // Repeats every 4 m.
        assert_eq!(a.weight(IVec2::new(1, 1)), a.weight(IVec2::new(5, 9)));
        assert_eq!(a.weight(IVec2::new(1, 1)), 1.0);
        assert_eq!(a.weight(IVec2::new(3, 1)), 0.0);
    }

    #[test]
    fn pressure_scales_only_what_it_is_asked_to() {
        let off = PressureResponse::default();
        assert!(!off.is_active());
        assert_eq!(off.size_factor(Some(0.25)), 1.0);
        assert_eq!(off.strength_factor(Some(0.25)), 1.0);
        let both = PressureResponse {
            size: true,
            strength: true,
        };
        assert_eq!(both.size_factor(Some(0.25)), 0.25);
        assert_eq!(both.strength_factor(Some(0.25)), 0.25);
        assert_eq!(both.size_factor(Some(0.0)), MIN_PRESSURE_SIZE);
        assert_eq!(both.strength_factor(None), 1.0);
        assert_eq!(both.strength_factor(Some(f32::NAN)), 1.0);
    }

    #[test]
    fn flatten_direction_slope_and_terraces_pick_the_target() {
        let plane = FlattenPlane::level(Vec2::new(4.0, 4.0), 10.0);
        let plain = FlattenOptions::default();
        assert!(!plain.is_active());
        assert_eq!(plane.target(&plain, IVec2::new(0, 0), 3.0), Some(10.0));
        let raise = FlattenOptions {
            direction: FlattenDirection::RaiseOnly,
            ..plain
        };
        assert_eq!(plane.target(&raise, IVec2::ZERO, 3.0), Some(10.0));
        assert_eq!(plane.target(&raise, IVec2::ZERO, 12.0), None);
        let lower = FlattenOptions {
            direction: FlattenDirection::LowerOnly,
            ..plain
        };
        assert_eq!(plane.target(&lower, IVec2::ZERO, 3.0), None);
        assert_eq!(plane.target(&lower, IVec2::ZERO, 12.0), Some(10.0));
        // Terraces: levels every 2 m through 10 m.
        let terrace = FlattenOptions {
            terrace_step: 2.0,
            ..plain
        };
        assert_eq!(plane.target(&terrace, IVec2::ZERO, 13.2), Some(14.0));
        assert_eq!(plane.target(&terrace, IVec2::ZERO, 12.8), Some(12.0));
        assert_eq!(plane.target(&terrace, IVec2::ZERO, 5.1), Some(6.0));
        // A slope: a surface rising 0.5 m per column gives that tangent plane.
        let slope = FlattenPlane::tangent(Vec2::new(4.0, 4.0), 10.0, 2.0, |p| 0.5 * p.x);
        assert!((slope.gradient - Vec2::new(0.5, 0.0)).length() < 1e-6);
        assert_eq!(slope.height_at(Vec2::new(8.0, 0.0)), 12.0);
        let sloped = FlattenOptions { slope: true, ..plain };
        assert!(sloped.is_active());
        assert_eq!(slope.target(&sloped, IVec2::new(0, 9), 0.0), Some(8.0));
        for d in FlattenDirection::ALL {
            assert_eq!(FlattenDirection::from_name(d.name()), Some(d));
        }
        for k in BrushSourceKind::ALL {
            assert_eq!(BrushSourceKind::from_name(k.name()), Some(k));
        }
    }
}
