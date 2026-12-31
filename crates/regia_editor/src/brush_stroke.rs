// SPDX-License-Identifier: MIT OR Apache-2.0
// Portions ported from SubCraft (https://github.com/Aalzard/subcraft, commit 17e35fb8d1bbf043559c87b79996dbf630245a36),
// crates/paint/src/path.rs (weighted moving average, lazy-mouse rope, rand01).
// Copyright (c) Aalzard and the SubCraft contributors.
// Portions ported from TextureCraft (https://github.com/storytold/texturecraft, commit 9db7c11ba5a51955e6b9b9c6edd4d42064510af7),
// crates/paint/src/brush.rs (mirror signs, radial turns, pressure size factor) and crates/paint/src/stroke.rs.
// Copyright (c) ArtCraft Team and the TextureCraft contributors.
// Licensed under the MIT License or the Apache License, Version 2.0, at your option
// (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! Shared brush-stroke sampler (ADR-15275).
//!
//! One sampler feeds every editor brush. With the default settings (stabilizer off, lazy mouse off,
//! jitter off, symmetry off, pressure-size off, spacing fraction 0.25) the sampler is not used:
//! each brush keeps the dab placement it had before this module. Turning any of those controls on
//! resamples the pointer path: a weighted moving average, a lazy-mouse rope, even dab spacing,
//! deterministic jitter, mirror copies and radial copies.
//!
//! UV island projection is not part of this sampler. The editor brushes address vertices, height
//! samples and instance positions, so a dab stays in the same space as the input points.

use regia_agent::protocol::{INVALID_PARAMS, RpcError, UNSUPPORTED};
use regia_agent::schema::MethodSchema;
use regia_core::math::{Quat, Vec2, Vec3};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::viewport_agent::Handler;

/// Preference key holding every brush's stroke settings as one JSON object.
pub const STROKE_PREFS_KEY: &str = "brushes.stroke_settings";

/// Sculpt, paint, mask and hole brushes.
pub const BRUSH_TERRAIN: &str = "terrain";
/// Vertex color and vertex weight painting.
pub const BRUSH_MESH: &str = "mesh_paint";
/// Cloth map painting.
pub const BRUSH_CLOTH: &str = "cloth";
/// Instance placement on a surface.
pub const BRUSH_FOLIAGE: &str = "foliage";
/// Grass density painting.
pub const BRUSH_GRASS: &str = "grass";
/// Scatter-class painting.
pub const BRUSH_SCATTER: &str = "scatter";

/// Brush ids the panel and the agent accept, in panel order.
pub const BRUSH_IDS: [&str; 6] = [
    BRUSH_TERRAIN,
    BRUSH_MESH,
    BRUSH_CLOTH,
    BRUSH_FOLIAGE,
    BRUSH_GRASS,
    BRUSH_SCATTER,
];

/// Default dab spacing as a fraction of the brush radius (one quarter, matching mesh brushes).
pub const DEFAULT_SPACING: f32 = 0.25;

/// Largest stabilizer weight. A weight of 1 would leave the brush where it started.
pub const MAX_STABILIZER: f32 = 0.95;

/// Most radial copies, including the original dab.
pub const MAX_RADIAL: u32 = 32;

/// Most dabs one stroke may emit, including symmetry copies.
pub const MAX_DABS: usize = 16_384;

const SPACING_EPSILON: f32 = 1.0e-5;

/// Why a stroke could not be expanded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExpandError {
    /// The input had no points.
    Empty,
    /// The dab cap would be exceeded.
    DabLimit,
}

/// One pointer sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputPoint {
    /// Position in the brush's space.
    pub position: Vec3,
    /// Pen pressure, `0..=1`. A mouse uses `1.0`.
    pub pressure: f32,
    /// When set, this sample does not interpolate from the previous one.
    pub starts_segment: bool,
}

/// One emitted dab before a brush wraps it in its own stamp type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DabSample {
    /// Center, after jitter and symmetry.
    pub position: Vec3,
    /// Pressure used for this dab, lerped along the segment.
    pub pressure: f32,
    /// Footprint radius after the pressure size factor.
    pub radius: f32,
    /// Strength after pressure, when pressure scales strength.
    pub strength: f32,
}

/// Controls shared by every brush. Stored per brush id.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrokeSettings {
    /// Dab spacing as a fraction of the radius. `0` keeps a dab on each accepted sample.
    pub spacing: f32,
    /// Weight of the running average, `0..=0.95`. `0` leaves the pointer unchanged.
    pub stabilizer: f32,
    /// Lazy-mouse rope length in the same units as the positions. `0` turns it off.
    pub lazy: f32,
    /// Position jitter as a fraction of the radius. `0` turns it off.
    pub jitter: f32,
    /// Seed for [`rand01`].
    pub jitter_seed: u32,
    /// Mirror across the plane through [`Self::origin`] with normal X.
    pub mirror_x: bool,
    /// Mirror across the plane through [`Self::origin`] with normal Y.
    pub mirror_y: bool,
    /// Mirror across the plane through [`Self::origin`] with normal Z.
    pub mirror_z: bool,
    /// Radial copies about [`Self::radial_axis`] through [`Self::origin`]. `0` or `1` is off.
    pub radial_count: u32,
    /// `0` is X, `1` is Y, `2` is Z.
    pub radial_axis: u8,
    /// Point the mirror planes and the radial axis pass through.
    pub origin: [f32; 3],
    /// When set, pressure scales the radius down toward [`Self::min_size`].
    pub pressure_size: bool,
    /// Smallest radius fraction a light pen still draws.
    pub min_size: f32,
    /// When set, pressure scales strength. Mesh dabs already do this; the default stays on.
    pub pressure_strength: bool,
}

impl Default for StrokeSettings {
    fn default() -> Self {
        Self {
            spacing: DEFAULT_SPACING,
            stabilizer: 0.0,
            lazy: 0.0,
            jitter: 0.0,
            jitter_seed: 1,
            mirror_x: false,
            mirror_y: false,
            mirror_z: false,
            radial_count: 1,
            radial_axis: 1,
            origin: [0.0; 3],
            pressure_size: false,
            min_size: 0.05,
            pressure_strength: true,
        }
    }
}

impl StrokeSettings {
    /// `true` when every quality control is off, so the brush's previous dab placement applies.
    ///
    /// The spacing fraction is part of this: a value other than [`DEFAULT_SPACING`] selects the
    /// even spacing walk. The other controls select it on their own.
    #[must_use]
    pub fn is_passthrough(self) -> bool {
        self.sanitized().passthrough_raw()
    }

    /// Clamps every field into the range the sampler accepts.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let finite = |value: f32, min: f32, max: f32, fallback: f32| {
            if value.is_finite() {
                value.clamp(min, max)
            } else {
                fallback
            }
        };
        let origin = self
            .origin
            .map(|value| if value.is_finite() { value } else { 0.0 });
        Self {
            spacing: finite(self.spacing, 0.0, 4.0, DEFAULT_SPACING),
            stabilizer: finite(self.stabilizer, 0.0, MAX_STABILIZER, 0.0),
            lazy: finite(self.lazy, 0.0, 1.0e6, 0.0),
            jitter: finite(self.jitter, 0.0, 1.0, 0.0),
            jitter_seed: self.jitter_seed,
            mirror_x: self.mirror_x,
            mirror_y: self.mirror_y,
            mirror_z: self.mirror_z,
            radial_count: self.radial_count.min(MAX_RADIAL),
            radial_axis: self.radial_axis.min(2),
            origin,
            pressure_size: self.pressure_size,
            min_size: finite(self.min_size, 0.0, 1.0, 0.05),
            pressure_strength: self.pressure_strength,
        }
    }

    fn passthrough_raw(self) -> bool {
        self.stabilizer <= 0.0
            && self.lazy <= 0.0
            && self.jitter <= 0.0
            && !self.mirror_x
            && !self.mirror_y
            && !self.mirror_z
            && self.radial_count <= 1
            && !self.pressure_size
            && self.pressure_strength
            && (self.spacing - DEFAULT_SPACING).abs() <= SPACING_EPSILON
    }

    fn to_json(self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

/// Fraction of the radius a dab keeps at `pressure` when size pressure is on.
#[must_use]
pub fn size_factor(settings: StrokeSettings, pressure: f32) -> f32 {
    let settings = settings.sanitized();
    let pressure = if pressure.is_finite() {
        pressure.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if settings.pressure_size && pressure < 1.0 {
        let min_size = settings.min_size;
        min_size + (1.0 - min_size) * pressure
    } else {
        1.0
    }
}

/// Distance between dabs for one sample.
///
/// A spacing fraction of [`DEFAULT_SPACING`] keeps `absolute_spacing` (the brush's own spacing).
/// Any other fraction uses `fraction * radius`, then the pressure size factor.
#[must_use]
pub fn spacing_distance(settings: StrokeSettings, radius: f32, absolute_spacing: f32, pressure: f32) -> f32 {
    let settings = settings.sanitized();
    let scale = size_factor(settings, pressure);
    let base = if (settings.spacing - DEFAULT_SPACING).abs() > SPACING_EPSILON {
        settings.spacing * radius.max(0.0)
    } else {
        absolute_spacing.max(0.0)
    };
    (base * scale).max(0.0)
}

/// Deterministic value in `[0, 1)` for one stamp of one stream.
///
/// SplitMix finalizer: `seed` and `stamp` form the 64-bit state, `stream` mixes in, then three
/// multiply-xorshift rounds. The top 24 bits become the fraction.
#[must_use]
pub fn rand01(seed: u32, stamp: u32, stream: u32) -> f32 {
    let mut x = (u64::from(seed) << 32) | u64::from(stamp);
    x ^= u64::from(stream).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    (x >> 40) as f32 / (1u64 << 24) as f32
}

/// The legacy expander: the first point, then along each segment enough steps that the gap is at
/// most `spacing`, including the segment end. A segment that starts a new piece, or a spacing of
/// `0`, emits the end only.
///
/// # Errors
/// [`ExpandError::Empty`] or [`ExpandError::DabLimit`].
pub fn expand_legacy(
    points: &[InputPoint],
    spacing: f32,
    max_dabs: usize,
) -> Result<Vec<(Vec3, f32)>, ExpandError> {
    let Some(first) = points.first() else {
        return Err(ExpandError::Empty);
    };
    let mut out = Vec::with_capacity(points.len());
    out.push((first.position, first.pressure));
    for pair in points.windows(2) {
        let start = pair[0];
        let end = pair[1];
        let steps = if end.starts_segment || spacing == 0.0 {
            1.0
        } else {
            (start.position.distance(end.position) / spacing).ceil().max(1.0)
        };
        if steps > (max_dabs.saturating_sub(out.len())) as f32 {
            return Err(ExpandError::DabLimit);
        }
        let steps_usize = steps as usize;
        for step in 1..steps_usize {
            let t = step as f32 / steps;
            let pressure = start.pressure + (end.pressure - start.pressure) * t;
            out.push((start.position.lerp(end.position, t), pressure));
        }
        out.push((end.position, end.pressure));
    }
    Ok(out)
}

/// Resamples `points` with [`StrokeSettings`] and emits one dab per stamp, then the symmetry copies.
///
/// # Errors
/// [`ExpandError::Empty`] or [`ExpandError::DabLimit`].
pub fn expand_dabs(
    points: &[InputPoint],
    radius: f32,
    strength: f32,
    absolute_spacing: f32,
    settings: StrokeSettings,
    max_dabs: usize,
) -> Result<Vec<DabSample>, ExpandError> {
    if points.is_empty() {
        return Err(ExpandError::Empty);
    }
    let mut sampler = Sampler::new(radius, strength, absolute_spacing, settings, max_dabs);
    for point in points {
        if point.starts_segment && sampler.started() {
            sampler.finish()?;
            sampler.reset_path();
        }
        sampler.push(point.position, point.pressure)?;
    }
    sampler.finish()?;
    Ok(sampler.dabs)
}

#[derive(Clone, Debug)]
struct PathState {
    last: Option<Vec3>,
    /// Center of the last dab before jitter. The next dab sits on the circle of radius `spacing`
    /// around this point, so a bend does not pull two dabs closer than the spacing.
    last_emit: Option<Vec3>,
    last_pressure: f32,
    lazy_pos: Option<Vec3>,
    smooth: Option<Vec3>,
    cursor: Option<Vec3>,
    dir: Vec3,
}

impl Default for PathState {
    fn default() -> Self {
        Self {
            last: None,
            last_emit: None,
            last_pressure: 1.0,
            lazy_pos: None,
            smooth: None,
            cursor: None,
            dir: Vec3::X,
        }
    }
}

struct Sampler {
    radius: f32,
    strength: f32,
    absolute_spacing: f32,
    settings: StrokeSettings,
    max_dabs: usize,
    stamp: u32,
    /// When false, [`Sampler::emit`] stores the base center and the caller mirrors it once.
    apply_symmetry: bool,
    path: PathState,
    dabs: Vec<DabSample>,
}

impl Sampler {
    fn new(
        radius: f32,
        strength: f32,
        absolute_spacing: f32,
        settings: StrokeSettings,
        max_dabs: usize,
    ) -> Self {
        Self {
            radius,
            strength,
            absolute_spacing,
            settings: settings.sanitized(),
            max_dabs,
            stamp: 0,
            apply_symmetry: true,
            path: PathState::default(),
            dabs: Vec::new(),
        }
    }

    fn started(&self) -> bool {
        self.path.cursor.is_some()
    }

    fn reset_path(&mut self) {
        self.path = PathState::default();
    }

    fn push(&mut self, position: Vec3, pressure: f32) -> Result<(), ExpandError> {
        if !position.is_finite() {
            return Ok(());
        }
        let pressure = if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.path.cursor = Some(position);
        let cursor = smooth_cursor(&mut self.path, position, self.settings.stabilizer);
        let target = lazy_target(&mut self.path, cursor, self.settings.lazy);
        let spacing = spacing_distance(self.settings, self.radius, self.absolute_spacing, pressure);
        self.walk(target, pressure, spacing)
    }

    fn finish(&mut self) -> Result<(), ExpandError> {
        let Some(cursor) = self.path.cursor else {
            return Ok(());
        };
        self.path.lazy_pos = Some(cursor);
        self.path.smooth = Some(cursor);
        let pressure = self.path.last_pressure;
        let spacing = spacing_distance(self.settings, self.radius, self.absolute_spacing, pressure);
        self.walk(cursor, pressure, spacing)
    }

    fn walk(&mut self, to: Vec3, pressure: f32, spacing: f32) -> Result<(), ExpandError> {
        if !to.is_finite() {
            return Ok(());
        }
        let Some(from) = self.path.last else {
            self.emit(to, pressure, self.path.dir)?;
            self.path.last = Some(to);
            self.path.last_emit = Some(to);
            self.path.last_pressure = pressure;
            return Ok(());
        };
        let seg = to - from;
        let len = seg.length();
        if len < 1.0e-6 {
            self.path.last_pressure = pressure;
            return Ok(());
        }
        let dir = seg / len;
        self.path.dir = dir;
        if spacing <= 0.0 {
            self.emit(to, pressure, dir)?;
            self.path.last = Some(to);
            self.path.last_emit = Some(to);
            self.path.last_pressure = pressure;
            return Ok(());
        }
        // Arc-length steps leave a short chord across a bend. Each new dab is the first point
        // on this segment at euclidean distance `spacing` from the previous dab.
        let mut center = self.path.last_emit.unwrap_or(from);
        let mut after = 0.0_f32;
        for _ in 0..self.max_dabs {
            let Some(t) = spacing_along(center, from, dir, len, spacing, after) else {
                break;
            };
            let at = from + dir * t;
            let along = (t / len).clamp(0.0, 1.0);
            let sample_pressure = self.path.last_pressure + (pressure - self.path.last_pressure) * along;
            self.emit(at, sample_pressure, dir)?;
            center = at;
            after = t;
            self.path.last_emit = Some(at);
        }
        self.path.last = Some(to);
        self.path.last_pressure = pressure;
        Ok(())
    }

    fn emit(&mut self, position: Vec3, pressure: f32, dir: Vec3) -> Result<(), ExpandError> {
        let radius = self.radius * size_factor(self.settings, pressure);
        let jitter = jitter_offset(
            dir,
            radius,
            self.settings.jitter,
            self.settings.jitter_seed,
            self.stamp,
        );
        self.stamp = self.stamp.saturating_add(1);
        let center = position + jitter;
        let strength = if self.settings.pressure_strength {
            self.strength * pressure.clamp(0.0, 1.0)
        } else {
            self.strength
        };
        let copies = if self.apply_symmetry {
            symmetry_copies(center, self.settings)
        } else {
            vec![center]
        };
        for copy in copies {
            if self.dabs.len() >= self.max_dabs {
                return Err(ExpandError::DabLimit);
            }
            self.dabs.push(DabSample {
                position: copy,
                pressure,
                radius,
                strength,
            });
        }
        Ok(())
    }
}

/// Smallest distance `t` along `from + dir * t` (`dir` is a unit vector, `0 < t <= len`)
/// where the point is `spacing` from `center` and `t` is past `after`.
fn spacing_along(center: Vec3, from: Vec3, dir: Vec3, len: f32, spacing: f32, after: f32) -> Option<f32> {
    if !(spacing.is_finite() && spacing > 0.0 && len.is_finite()) {
        return None;
    }
    let v = from - center;
    let b = 2.0 * v.dot(dir);
    let c = v.dot(v) - spacing * spacing;
    let disc = b * b - 4.0 * c;
    if disc < -1.0e-8 {
        return None;
    }
    let root = disc.max(0.0).sqrt();
    let mut best: Option<f32> = None;
    for t in [(-b - root) * 0.5, (-b + root) * 0.5] {
        if t > after + 1.0e-4 && t <= len + 1.0e-3 {
            let t = t.min(len);
            best = Some(best.map_or(t, |prev| prev.min(t)));
        }
    }
    best
}

fn smooth_cursor(path: &mut PathState, cursor: Vec3, stabilizer: f32) -> Vec3 {
    let w = stabilizer.clamp(0.0, MAX_STABILIZER);
    if w > 0.0 {
        let avg = path.smooth.unwrap_or(cursor);
        let avg = avg + (cursor - avg) * (1.0 - w);
        path.smooth = Some(avg);
        avg
    } else {
        path.smooth = Some(cursor);
        cursor
    }
}

fn lazy_target(path: &mut PathState, cursor: Vec3, lazy: f32) -> Vec3 {
    if lazy > 0.0 {
        let brush = path.lazy_pos.unwrap_or(cursor);
        let delta = cursor - brush;
        let len = delta.length();
        let moved = if len > lazy {
            brush + delta * ((len - lazy) / len)
        } else {
            brush
        };
        path.lazy_pos = Some(moved);
        moved
    } else {
        cursor
    }
}

fn jitter_offset(dir: Vec3, radius: f32, amount: f32, seed: u32, stamp: u32) -> Vec3 {
    if amount <= 0.0 || radius <= 0.0 {
        return Vec3::ZERO;
    }
    let len = dir.length();
    let axis = if len > 1.0e-8 { dir / len } else { Vec3::X };
    let helper = if axis.y.abs() < 0.9 { Vec3::Y } else { Vec3::X };
    let side = helper.cross(axis);
    let side_len = side.length();
    if side_len <= 1.0e-8 {
        return Vec3::ZERO;
    }
    let side = side / side_len;
    let up = axis.cross(side);
    let a = rand01(seed, stamp, 0) - 0.5;
    let b = rand01(seed, stamp, 1) - 0.5;
    (side * a + up * b) * (2.0 * amount * radius)
}

fn mirror_signs(settings: StrokeSettings) -> Vec<Vec3> {
    let mut signs = vec![Vec3::ONE];
    if !(settings.mirror_x || settings.mirror_y || settings.mirror_z) {
        return signs;
    }
    for sign in [
        Vec3::new(-1.0, 1.0, 1.0),
        Vec3::new(1.0, -1.0, 1.0),
        Vec3::new(-1.0, -1.0, 1.0),
        Vec3::new(1.0, 1.0, -1.0),
        Vec3::new(-1.0, 1.0, -1.0),
        Vec3::new(1.0, -1.0, -1.0),
        Vec3::NEG_ONE,
    ] {
        let keep = (sign.x > 0.0 || settings.mirror_x)
            && (sign.y > 0.0 || settings.mirror_y)
            && (sign.z > 0.0 || settings.mirror_z);
        if keep && sign != Vec3::ONE {
            signs.push(sign);
        }
    }
    signs
}

/// `position` plus its mirror and radial copies. The original is first.
#[must_use]
pub fn symmetry_copies(position: Vec3, settings: StrokeSettings) -> Vec<Vec3> {
    let settings = settings.sanitized();
    let origin = Vec3::from_array(settings.origin);
    let mut out: Vec<Vec3> = mirror_signs(settings)
        .into_iter()
        .map(|sign| origin + (position - origin) * sign)
        .collect();
    if settings.radial_count > 1 {
        let axis = match settings.radial_axis {
            0 => Vec3::X,
            1 => Vec3::Y,
            _ => Vec3::Z,
        };
        let base = out.clone();
        let count = settings.radial_count;
        for copy in 1..count {
            let angle = copy as f32 * std::f32::consts::TAU / count as f32;
            let turn = Quat::from_axis_angle(axis, angle);
            for point in &base {
                out.push(origin + turn * (*point - origin));
            }
        }
    }
    out
}

/// Latest pen sample. A mouse leaves [`PenPose::from_device`] false and pressure at 1.
#[derive(Clone, Copy, Debug, PartialEq, Resource)]
pub struct PenPose {
    /// Pressure in `0..=1`.
    pub pressure: f32,
    /// Tilt in radians. X is the stylus altitude when the platform reports it; Y stays 0.
    /// winit 0.30 has no tilt vector of its own, and rotation is not provided, so
    /// [`Self::rotation`] stays 0.
    pub tilt: Vec2,
    /// Stylus rotation in radians. winit 0.30 does not report it.
    pub rotation: f32,
    /// Set when a touch or touchpad-pressure event produced this sample.
    pub from_device: bool,
}

impl Default for PenPose {
    fn default() -> Self {
        Self {
            pressure: 1.0,
            tilt: Vec2::ZERO,
            rotation: 0.0,
            from_device: false,
        }
    }
}

impl PenPose {
    /// Mouse fallback: pressure 1, no tilt, no rotation.
    #[must_use]
    pub fn mouse() -> Self {
        Self::default()
    }

    /// A normalized pressure and an optional altitude angle in radians.
    #[must_use]
    pub fn from_force(pressure: f32, altitude: Option<f32>) -> Self {
        let pressure = if pressure.is_finite() {
            pressure.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let tilt = altitude
            .filter(|angle| angle.is_finite())
            .map(|angle| Vec2::new(angle, 0.0))
            .unwrap_or(Vec2::ZERO);
        Self {
            pressure,
            tilt,
            rotation: 0.0,
            from_device: true,
        }
    }
}

/// Reads a winit window event into a [`PenPose`] when the event carries pressure.
///
/// A mouse button is the fallback (pressure 1, tilt 0, rotation 0). Other events return `None`
/// so a stored pen sample is left as it was. winit 0.30 exposes pressure on touch and on
/// `TouchpadPressure`, and altitude on a calibrated touch force. It does not expose stylus twist,
/// so rotation stays 0.
#[must_use]
pub fn pen_pose_from_winit(event: &winit::event::WindowEvent) -> Option<PenPose> {
    use winit::event::{Force, WindowEvent};
    match event {
        WindowEvent::TouchpadPressure { pressure, .. } => Some(PenPose::from_force(*pressure, None)),
        WindowEvent::Touch(touch) => {
            let force = touch.force?;
            let altitude = match force {
                Force::Calibrated { altitude_angle, .. } => altitude_angle.map(|angle| angle as f32),
                Force::Normalized(_) => None,
            };
            let pressure = force.normalized() as f32;
            Some(PenPose::from_force(pressure, altitude))
        }
        WindowEvent::MouseInput { .. } => Some(PenPose::mouse()),
        _ => None,
    }
}

/// Per-brush settings for the session, loaded once from [`STROKE_PREFS_KEY`].
#[derive(Clone, Debug, Default, Resource)]
pub struct BrushStrokeBank {
    brushes: [StrokeSettings; 6],
}

impl BrushStrokeBank {
    fn index(brush: &str) -> Option<usize> {
        BRUSH_IDS.iter().position(|id| *id == brush)
    }

    /// Settings for `brush`, or the default when the id is unknown.
    #[must_use]
    pub fn get(&self, brush: &str) -> StrokeSettings {
        Self::index(brush)
            .map(|index| self.brushes[index])
            .unwrap_or_default()
    }

    fn set(&mut self, brush: &str, settings: StrokeSettings) -> bool {
        let Some(index) = Self::index(brush) else {
            return false;
        };
        self.brushes[index] = settings.sanitized();
        true
    }

    fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        for (id, settings) in BRUSH_IDS.iter().zip(self.brushes.iter()) {
            object.insert((*id).to_owned(), settings.to_json());
        }
        Value::Object(object)
    }

    fn from_json(text: &str) -> Self {
        let mut bank = Self {
            brushes: [StrokeSettings::default(); 6],
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return bank;
        };
        let Some(object) = value.as_object() else {
            return bank;
        };
        for (id, entry) in object {
            if let Ok(settings) = serde_json::from_value::<StrokeSettings>(entry.clone()) {
                bank.set(id, settings);
            }
        }
        bank
    }
}

/// Loads the bank from preferences on first use.
pub fn ensure_bank(world: &mut World) {
    if world.get_resource::<BrushStrokeBank>().is_some() {
        return;
    }
    let text = world
        .get_resource::<EditorPreferences>()
        .map(|prefs| prefs.text(STROKE_PREFS_KEY))
        .unwrap_or_default();
    let bank = if text.is_empty() {
        BrushStrokeBank::default()
    } else {
        BrushStrokeBank::from_json(&text)
    };
    world.insert_resource(bank);
}

/// Settings saved for `brush`. Missing state is the default (passthrough).
#[must_use]
pub fn settings_for(world: &World, brush: &str) -> StrokeSettings {
    world
        .get_resource::<BrushStrokeBank>()
        .map(|bank| bank.get(brush))
        .unwrap_or_default()
}

fn persist(world: &mut World) {
    let Some(bank) = world.get_resource::<BrushStrokeBank>().cloned() else {
        return;
    };
    let Ok(text) = serde_json::to_string(&bank.to_json()) else {
        return;
    };
    if let Some(mut prefs) = world.get_resource_mut::<EditorPreferences>() {
        let _ = prefs.set(STROKE_PREFS_KEY, &PrefValue::Text(text));
    }
}

/// Stores `settings` for `brush` and writes the preference when the editor has one.
pub fn store_settings(world: &mut World, brush: &str, settings: StrokeSettings) -> bool {
    ensure_bank(world);
    let stored = {
        let Some(mut bank) = world.get_resource_mut::<BrushStrokeBank>() else {
            return false;
        };
        bank.set(brush, settings)
    };
    if !stored {
        return false;
    }
    persist(world);
    true
}

/// The stroke controls for one brush. Returns whether a control changed.
pub fn stroke_section(ui: &mut egui::Ui, world: &mut World, brush: &str) -> bool {
    ensure_bank(world);
    let mut settings = settings_for(world, brush);
    let mut changed = false;
    egui::CollapsingHeader::new(tr!("ed-brush-stroke-stroke", "Stroke"))
        .id_salt(("brush-stroke", brush))
        .show(ui, |ui| {
            changed |= ui
                .add(
                    egui::Slider::new(&mut settings.spacing, 0.0..=4.0)
                        .clamping(egui::SliderClamping::Never)
                        .text(tr!("ed-brush-stroke-spacing", "Spacing")),
                )
                .on_hover_text(tr!(
                    "ed-brush-stroke-spacing-hint",
                    "Distance between dabs as a fraction of the radius. 0.25 keeps the brush's own spacing."
                ))
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut settings.stabilizer, 0.0..=MAX_STABILIZER)
                        .clamping(egui::SliderClamping::Never)
                        .text(tr!("ed-brush-stroke-stabilizer", "Stabilizer")),
                )
                .on_hover_text(tr!(
                    "ed-brush-stroke-stabilizer-hint",
                    "Smooths a shaky pointer. 0 follows the pointer."
                ))
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut settings.lazy, 0.0..=256.0)
                        .clamping(egui::SliderClamping::Never)
                        .text(tr!("ed-brush-stroke-lazy", "Lazy mouse")),
                )
                .on_hover_text(tr!(
                    "ed-brush-stroke-lazy-hint",
                    "Rope length. The brush trails the pointer until the rope is taut. 0 is off."
                ))
                .changed();
            changed |= ui
                .add(
                    egui::Slider::new(&mut settings.jitter, 0.0..=1.0)
                        .clamping(egui::SliderClamping::Never)
                        .text(tr!("ed-brush-stroke-jitter", "Jitter")),
                )
                .on_hover_text(tr!(
                    "ed-brush-stroke-jitter-hint",
                    "Random offset of each dab, as a fraction of the radius. The same stroke repeats."
                ))
                .changed();
            changed |= ui
                .checkbox(
                    &mut settings.mirror_x,
                    tr!("ed-brush-stroke-mirror-x", "Mirror X"),
                )
                .changed();
            changed |= ui
                .checkbox(
                    &mut settings.mirror_y,
                    tr!("ed-brush-stroke-mirror-y", "Mirror Y"),
                )
                .changed();
            changed |= ui
                .checkbox(
                    &mut settings.mirror_z,
                    tr!("ed-brush-stroke-mirror-z", "Mirror Z"),
                )
                .changed();
            let mut radial = settings.radial_count;
            changed |= ui
                .add(
                    egui::Slider::new(&mut radial, 1..=MAX_RADIAL)
                        .clamping(egui::SliderClamping::Never)
                        .text(tr!("ed-brush-stroke-radial", "Radial count")),
                )
                .on_hover_text(tr!(
                    "ed-brush-stroke-radial-hint",
                    "Copies around the radial axis. 1 is off."
                ))
                .changed();
            settings.radial_count = radial;
            let mut axis = u32::from(settings.radial_axis);
            if ui
                .add(
                    egui::Slider::new(&mut axis, 0..=2)
                        .text(tr!("ed-brush-stroke-radial-axis", "Radial axis"))
                        .custom_formatter(|value, _| match value.round() as u8 {
                            0 => tr!("ed-brush-stroke-axis-x", "X"),
                            1 => tr!("ed-brush-stroke-axis-y", "Y"),
                            _ => tr!("ed-brush-stroke-axis-z", "Z"),
                        }),
                )
                .changed()
            {
                settings.radial_axis = axis.min(2) as u8;
                changed = true;
            }
            changed |= ui
                .checkbox(
                    &mut settings.pressure_size,
                    tr!("ed-brush-stroke-pressure-size", "Pressure affects size"),
                )
                .on_hover_text(tr!(
                    "ed-brush-stroke-pressure-size-hint",
                    "A light pen draws a smaller dab. A mouse stays at full size."
                ))
                .changed();
        });
    if changed {
        store_settings(world, brush, settings);
    }
    changed
}

/// Validates the stroke-settings preference. Empty is the default. Any other value is a JSON object.
///
/// # Errors
/// A message naming the key when the text is not an object.
pub fn check_pref(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(_)) => Ok(()),
        _ => Err(format!(
            "{STROKE_PREFS_KEY} takes a JSON object of brush ids, or \"\" for the defaults"
        )),
    }
}

/// What a live drag should do with the newest pointer sample.
#[derive(Clone, Debug, PartialEq)]
pub enum PathStep {
    /// Quality controls are off. The caller paints its original segment.
    Legacy,
    /// Segments to paint, in the same 2D space as the samples. Empty when the lazy rope has not moved.
    Resampled {
        /// `(from, to)` pairs, including symmetry copies.
        segments: Vec<(Vec2, Vec2)>,
    },
}

/// Incremental sampler for a drag. Seeded at the stroke start, then one sample at a time.
#[derive(Clone, Debug, Resource)]
pub struct LiveBrushPath {
    brush: String,
    sampler: LiveSampler,
}

#[derive(Clone, Debug)]
struct LiveSampler {
    inner: PathState,
    settings: StrokeSettings,
    radius: f32,
    absolute_spacing: f32,
    stamp: u32,
    tip: Option<Vec3>,
    emitted: usize,
}

impl LiveSampler {
    fn new(radius: f32, absolute_spacing: f32, settings: StrokeSettings) -> Self {
        Self {
            inner: PathState::default(),
            settings: settings.sanitized(),
            radius,
            absolute_spacing,
            stamp: 0,
            tip: None,
            emitted: 0,
        }
    }

    fn seed(&mut self, at: Vec3, pressure: f32) {
        let fresh = self.push_points(at, pressure);
        self.tip = fresh.last().copied().or(Some(at));
    }

    /// A sampler that records only the base center. Symmetry is applied once, on the segments.
    fn scratch(&self) -> Sampler {
        Sampler {
            radius: self.radius,
            strength: 1.0,
            absolute_spacing: self.absolute_spacing,
            settings: self.settings,
            max_dabs: MAX_DABS,
            stamp: self.stamp,
            apply_symmetry: false,
            path: self.inner.clone(),
            dabs: Vec::new(),
        }
    }

    fn absorb(&mut self, scratch: Sampler) -> Vec<Vec3> {
        self.stamp = scratch.stamp;
        self.inner = scratch.path;
        self.emitted = self.emitted.saturating_add(scratch.dabs.len());
        scratch.dabs.into_iter().map(|dab| dab.position).collect()
    }

    fn push_points(&mut self, position: Vec3, pressure: f32) -> Vec<Vec3> {
        let mut scratch = self.scratch();
        if scratch.push(position, pressure).is_err() {
            return Vec::new();
        }
        self.absorb(scratch)
    }

    fn finish_points(&mut self) -> Vec<Vec3> {
        let mut scratch = self.scratch();
        if scratch.finish().is_err() {
            return Vec::new();
        }
        self.absorb(scratch)
    }

    fn segments_from(&mut self, fresh: Vec<Vec3>) -> Vec<(Vec2, Vec2)> {
        let mut prev = self.tip;
        let mut segments = Vec::new();
        for point in fresh {
            if let Some(from) = prev {
                segments.extend(symmetry_segments(from, point, self.settings));
            }
            prev = Some(point);
            self.tip = Some(point);
        }
        segments
    }
}

fn symmetry_segments(from: Vec3, to: Vec3, settings: StrokeSettings) -> Vec<(Vec2, Vec2)> {
    let starts = symmetry_copies(from, settings);
    let ends = symmetry_copies(to, settings);
    starts
        .into_iter()
        .zip(ends)
        .map(|(a, b)| (Vec2::new(a.x, a.z), Vec2::new(b.x, b.z)))
        .collect()
}

/// Starts a live path when `brush` is not in passthrough. The first sample is the seed and is
/// not returned; the caller has already painted it.
pub fn begin_live(
    world: &mut World,
    brush: &str,
    at: Vec2,
    pressure: f32,
    radius: f32,
    absolute_spacing: f32,
) {
    let settings = settings_for(world, brush);
    if settings.is_passthrough() {
        if world
            .get_resource::<LiveBrushPath>()
            .is_some_and(|live| live.brush == brush)
        {
            world.remove_resource::<LiveBrushPath>();
        }
        return;
    }
    let mut sampler = LiveSampler::new(radius, absolute_spacing, settings);
    sampler.seed(Vec3::new(at.x, 0.0, at.y), pressure);
    world.insert_resource(LiveBrushPath {
        brush: brush.to_owned(),
        sampler,
    });
}

/// Advances the live path. [`PathStep::Legacy`] when this brush has no live path.
#[must_use]
pub fn take_advance(world: &mut World, brush: &str, to: Vec2, pressure: f32) -> PathStep {
    let Some(mut live) = world.remove_resource::<LiveBrushPath>() else {
        return PathStep::Legacy;
    };
    if live.brush != brush {
        world.insert_resource(live);
        return PathStep::Legacy;
    }
    let fresh = live.sampler.push_points(Vec3::new(to.x, 0.0, to.y), pressure);
    let segments = live.sampler.segments_from(fresh);
    world.insert_resource(live);
    PathStep::Resampled { segments }
}

/// The brush id of the live path, when one is running.
#[must_use]
pub fn live_brush_id(world: &World) -> Option<&str> {
    world
        .get_resource::<LiveBrushPath>()
        .map(|live| live.brush.as_str())
}

/// Catch-up at the end of a drag. Empty when this brush has no live path.
#[must_use]
pub fn finish_live(world: &mut World, brush: &str) -> Vec<(Vec2, Vec2)> {
    let Some(mut live) = world.remove_resource::<LiveBrushPath>() else {
        return Vec::new();
    };
    if live.brush != brush {
        world.insert_resource(live);
        return Vec::new();
    }
    let fresh = live.sampler.finish_points();
    live.sampler.segments_from(fresh)
}

/// Editor handlers for the three stroke methods. The schemas live in `regia_agent::schema`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            regia_agent::schema::BRUSH_STROKE_STATE.clone(),
            brush_stroke_state as Handler,
        ),
        (
            regia_agent::schema::BRUSH_STROKE_SET.clone(),
            brush_stroke_set as Handler,
        ),
        (regia_agent::schema::BRUSH_STROKE.clone(), brush_stroke as Handler),
    ]
}

fn fail(reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, "see book/agents/brush-stroke.md")
}

fn known_brush(name: &str) -> bool {
    BRUSH_IDS.contains(&name)
}

fn brush_stroke_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    ensure_bank(world);
    let pen = world.get_resource::<PenPose>().copied().unwrap_or_default();
    let brushes = match params.get("brush").filter(|value| !value.is_null()) {
        None => world
            .get_resource::<BrushStrokeBank>()
            .map(|bank| bank.to_json())
            .unwrap_or_else(|| BrushStrokeBank::default().to_json()),
        Some(value) => {
            let name = value
                .as_str()
                .ok_or_else(|| fail("brush_stroke_bad_value", "`brush` must be a string"))?;
            if !known_brush(name) {
                return Err(fail(
                    "brush_stroke_unknown",
                    "brush must be terrain, mesh_paint, cloth, foliage, grass or scatter",
                ));
            }
            json!({ name: settings_for(world, name) })
        }
    };
    Ok(json!({
        "brushes": brushes,
        "pen": {
            "pressure": pen.pressure,
            "tilt": [pen.tilt.x, pen.tilt.y],
            "rotation": pen.rotation,
            "from_device": pen.from_device,
        }
    }))
}

fn optional_f32(params: &Value, key: &str) -> Result<Option<f32>, RpcError> {
    match params.get(key).filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => {
            let number = value.as_f64().ok_or_else(|| {
                fail(
                    "brush_stroke_bad_value",
                    format!("`{key}` must be a finite number"),
                )
            })?;
            let number = number as f32;
            if !number.is_finite() {
                return Err(fail(
                    "brush_stroke_bad_value",
                    format!("`{key}` must be a finite number"),
                ));
            }
            Ok(Some(number))
        }
    }
}

fn optional_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key).filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| fail("brush_stroke_bad_value", format!("`{key}` must be a boolean"))),
    }
}

fn brush_stroke_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    ensure_bank(world);
    let name = params
        .get("brush")
        .and_then(Value::as_str)
        .ok_or_else(|| fail("brush_stroke_bad_value", "`brush` is required"))?;
    if !known_brush(name) {
        return Err(fail(
            "brush_stroke_unknown",
            "brush must be terrain, mesh_paint, cloth, foliage, grass or scatter",
        ));
    }
    let mut settings = settings_for(world, name);
    if let Some(spacing) = optional_f32(params, "spacing")? {
        settings.spacing = spacing;
    }
    if let Some(stabilizer) = optional_f32(params, "stabilizer")? {
        settings.stabilizer = stabilizer;
    }
    if let Some(lazy) = optional_f32(params, "lazy")? {
        settings.lazy = lazy;
    }
    if let Some(jitter) = optional_f32(params, "jitter")? {
        settings.jitter = jitter;
    }
    if let Some(seed) = params.get("jitter_seed").filter(|value| !value.is_null()) {
        let seed = seed.as_u64().ok_or_else(|| {
            fail(
                "brush_stroke_bad_value",
                "`jitter_seed` must be an integer from 0 to 4294967295",
            )
        })?;
        settings.jitter_seed = u32::try_from(seed).map_err(|_| {
            fail(
                "brush_stroke_bad_value",
                "`jitter_seed` must be an integer from 0 to 4294967295",
            )
        })?;
    }
    if let Some(mirror_x) = optional_bool(params, "mirror_x")? {
        settings.mirror_x = mirror_x;
    }
    if let Some(mirror_y) = optional_bool(params, "mirror_y")? {
        settings.mirror_y = mirror_y;
    }
    if let Some(mirror_z) = optional_bool(params, "mirror_z")? {
        settings.mirror_z = mirror_z;
    }
    if let Some(radial) = params.get("radial_count").filter(|value| !value.is_null()) {
        let radial = radial.as_u64().ok_or_else(|| {
            fail(
                "brush_stroke_bad_value",
                "`radial_count` must be an integer from 1 to 32",
            )
        })?;
        if !(1..=u64::from(MAX_RADIAL)).contains(&radial) {
            return Err(fail(
                "brush_stroke_bad_value",
                "`radial_count` must be an integer from 1 to 32",
            ));
        }
        settings.radial_count = radial as u32;
    }
    if let Some(axis) = params.get("radial_axis").filter(|value| !value.is_null()) {
        let axis = axis
            .as_u64()
            .ok_or_else(|| fail("brush_stroke_bad_value", "`radial_axis` must be 0, 1 or 2"))?;
        if axis > 2 {
            return Err(fail("brush_stroke_bad_value", "`radial_axis` must be 0, 1 or 2"));
        }
        settings.radial_axis = axis as u8;
    }
    if let Some(origin) = params.get("origin").filter(|value| !value.is_null()) {
        let values = origin
            .as_array()
            .ok_or_else(|| fail("brush_stroke_bad_value", "`origin` must be three finite numbers"))?;
        if values.len() != 3 {
            return Err(fail(
                "brush_stroke_bad_value",
                "`origin` must be three finite numbers",
            ));
        }
        let mut coords = [0.0; 3];
        for (slot, value) in coords.iter_mut().zip(values) {
            let number = value
                .as_f64()
                .ok_or_else(|| fail("brush_stroke_bad_value", "`origin` must be three finite numbers"))?
                as f32;
            if !number.is_finite() {
                return Err(fail(
                    "brush_stroke_bad_value",
                    "`origin` must be three finite numbers",
                ));
            }
            *slot = number;
        }
        settings.origin = coords;
    }
    if let Some(pressure_size) = optional_bool(params, "pressure_size")? {
        settings.pressure_size = pressure_size;
    }
    if let Some(min_size) = optional_f32(params, "min_size")? {
        settings.min_size = min_size;
    }
    if let Some(pressure_strength) = optional_bool(params, "pressure_strength")? {
        settings.pressure_strength = pressure_strength;
    }
    settings = settings.sanitized();
    if !store_settings(world, name, settings) {
        return Err(fail("brush_stroke_unknown", "unknown brush"));
    }
    Ok(json!({ "brush": name, "settings": settings }))
}

fn parse_points(params: &Value) -> Result<Vec<InputPoint>, RpcError> {
    let points = params
        .get("points")
        .and_then(Value::as_array)
        .ok_or_else(|| fail("brush_stroke_bad_value", "`points` must be an array of positions"))?;
    if points.is_empty() {
        return Err(fail(
            "brush_stroke_bad_value",
            "`points` needs at least one position",
        ));
    }
    if points.len() > 4096 {
        return Err(fail(
            "brush_stroke_bad_value",
            "`points` has at most 4096 positions",
        ));
    }
    let pressures = params.get("pressures").and_then(Value::as_array);
    let mut out = Vec::with_capacity(points.len());
    for (index, point) in points.iter().enumerate() {
        let coords = point
            .as_array()
            .ok_or_else(|| fail("brush_stroke_bad_value", "each point is [x, y] or [x, y, z]"))?;
        if coords.len() != 2 && coords.len() != 3 {
            return Err(fail(
                "brush_stroke_bad_value",
                "each point is [x, y] or [x, y, z]",
            ));
        }
        let mut position = Vec3::ZERO;
        for (axis, value) in coords.iter().enumerate() {
            let number = value
                .as_f64()
                .ok_or_else(|| fail("brush_stroke_bad_value", "each point is finite numbers"))?
                as f32;
            if !number.is_finite() {
                return Err(fail("brush_stroke_bad_value", "each point is finite numbers"));
            }
            match axis {
                0 => position.x = number,
                1 => position.y = number,
                _ => position.z = number,
            }
        }
        let pressure = pressures
            .and_then(|list| list.get(index))
            .map(|value| {
                value
                    .as_f64()
                    .map(|number| number as f32)
                    .ok_or_else(|| fail("brush_stroke_bad_value", "each pressure is a number from 0 to 1"))
            })
            .transpose()?
            .unwrap_or(1.0);
        if !(0.0..=1.0).contains(&pressure) {
            return Err(fail(
                "brush_stroke_bad_value",
                "each pressure is a number from 0 to 1",
            ));
        }
        out.push(InputPoint {
            position,
            pressure,
            starts_segment: false,
        });
    }
    Ok(out)
}

fn dabs_json(dabs: &[DabSample]) -> Value {
    Value::Array(
        dabs.iter()
            .map(|dab| {
                json!({
                    "position": [dab.position.x, dab.position.y, dab.position.z],
                    "pressure": dab.pressure,
                    "radius": dab.radius,
                    "strength": dab.strength,
                })
            })
            .collect(),
    )
}

fn brush_stroke(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    ensure_bank(world);
    let name = params
        .get("brush")
        .and_then(Value::as_str)
        .unwrap_or(BRUSH_TERRAIN);
    if !known_brush(name) {
        return Err(fail(
            "brush_stroke_unknown",
            "brush must be terrain, mesh_paint, cloth, foliage, grass or scatter",
        ));
    }
    let settings = settings_for(world, name);
    let points = parse_points(params)?;
    let radius = optional_f32(params, "radius")?.unwrap_or(1.0);
    if !(radius.is_finite() && radius > 0.0) {
        return Err(fail(
            "brush_stroke_bad_value",
            "`radius` must be finite and positive",
        ));
    }
    let strength = optional_f32(params, "strength")?.unwrap_or(1.0);
    if !(0.0..=1.0).contains(&strength) {
        return Err(fail("brush_stroke_bad_value", "`strength` must be from 0 to 1"));
    }
    let absolute = optional_f32(params, "spacing")?.unwrap_or(radius * DEFAULT_SPACING);
    if !(absolute.is_finite() && absolute >= 0.0) {
        return Err(fail(
            "brush_stroke_bad_value",
            "`spacing` must be finite and nonnegative",
        ));
    }
    let dabs = if settings.is_passthrough() {
        expand_legacy(&points, absolute, MAX_DABS)
            .map_err(|_| fail("brush_stroke_bad_value", "the stroke is empty or too long"))?
            .into_iter()
            .map(|(position, pressure)| DabSample {
                position,
                pressure,
                radius,
                strength: strength * pressure,
            })
            .collect::<Vec<_>>()
    } else {
        expand_dabs(&points, radius, strength, absolute, settings, MAX_DABS)
            .map_err(|_| fail("brush_stroke_bad_value", "the stroke is empty or too long"))?
    };
    let apply = optional_bool(params, "apply")?.unwrap_or(false);
    let mut applied = false;
    if apply {
        applied = apply_stroke(world, name, params, &points, &dabs)?;
    }
    Ok(json!({
        "brush": name,
        "dabs": dabs_json(&dabs),
        "applied": applied,
    }))
}

fn apply_stroke(
    world: &mut World,
    brush: &str,
    params: &Value,
    points: &[InputPoint],
    dabs: &[DabSample],
) -> Result<bool, RpcError> {
    match brush {
        BRUSH_MESH => apply_mesh(world, params, dabs),
        BRUSH_CLOTH => apply_cloth(world, dabs),
        BRUSH_TERRAIN | BRUSH_GRASS | BRUSH_SCATTER => apply_terrain_points(world, brush, params, points),
        _ => Err(fail(
            "brush_stroke_no_target",
            "this brush has no open target to paint",
        )),
    }
}

fn entity_param(params: &Value) -> Result<Option<Entity>, RpcError> {
    match params.get("entity").filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => {
            let bits = value
                .as_u64()
                .ok_or_else(|| fail("brush_stroke_bad_value", "`entity` must be an entity id"))?;
            Entity::try_from_bits(bits)
                .map(Some)
                .ok_or_else(|| fail("brush_stroke_bad_value", "`entity` must be an entity id"))
        }
    }
}

fn apply_mesh(world: &mut World, params: &Value, dabs: &[DabSample]) -> Result<bool, RpcError> {
    let Some(entity) = entity_param(params)? else {
        return Err(fail("brush_stroke_no_target", "mesh_paint apply needs an entity"));
    };
    let settings = crate::mesh_paint::PaintSettings::default();
    let painted: Vec<crate::mesh_brush::Dab> = dabs
        .iter()
        .map(|dab| crate::mesh_brush::Dab {
            position: dab.position,
            radius: dab.radius,
            falloff: settings.falloff,
            strength: dab.strength.clamp(0.0, 1.0),
        })
        .collect();
    let before = world.get::<regia_render::mesh_paint::MeshPaint>(entity).cloned();
    if let Some(after) = crate::mesh_paint::paint_stroke(world, entity, &painted, None, &settings) {
        let command = crate::mesh_paint::MeshPaintCommand {
            entity: entity.to_bits(),
            before,
            after: Some(after),
            label: "Mesh paint stroke",
        };
        crate::mesh_brush::commit_stroke(world, command);
        return Ok(true);
    }
    Ok(false)
}

fn apply_cloth(world: &mut World, dabs: &[DabSample]) -> Result<bool, RpcError> {
    let brush = world
        .get_resource::<crate::cloth_panel::ClothPanel>()
        .map(|panel| panel.brush.clone())
        .ok_or_else(|| fail("brush_stroke_no_target", "cloth paint has no open document"))?;
    let painted: Vec<crate::mesh_brush::Dab> = dabs
        .iter()
        .map(|dab| crate::mesh_brush::Dab {
            position: dab.position,
            radius: dab.radius,
            falloff: brush.falloff,
            strength: dab.strength.clamp(0.0, 1.0),
        })
        .collect();
    match crate::cloth_panel::paint_dabs(world, &painted, &brush) {
        Ok(result) => Ok(result.changed > 0),
        Err(error) => {
            if error.code.contains("no_doc") || error.code.contains("no_sim") {
                Err(fail("brush_stroke_no_target", "cloth paint has no open document"))
            } else {
                Err(fail("brush_stroke_bad_value", error.message))
            }
        }
    }
}

fn apply_terrain_points(
    world: &mut World,
    brush: &str,
    params: &Value,
    points: &[InputPoint],
) -> Result<bool, RpcError> {
    let Some(entity) = entity_param(params)? else {
        return Err(fail("brush_stroke_no_target", "terrain apply needs an entity"));
    };
    if points.is_empty() {
        return Ok(false);
    }
    if world.get_resource::<crate::terrain_tool::TerrainTool>().is_none() {
        world.init_resource::<crate::terrain_tool::TerrainTool>();
    }
    let Some(saved) = world
        .get_resource::<crate::terrain_tool::TerrainTool>()
        .map(|tool| {
            (
                tool.paint_mask,
                tool.paint_density,
                tool.paint_scatter,
                tool.pen_pressure,
            )
        })
    else {
        return Err(fail(
            "brush_stroke_no_target",
            "terrain apply needs a terrain entity that can take a stroke",
        ));
    };
    {
        let Some(mut tool) = world.get_resource_mut::<crate::terrain_tool::TerrainTool>() else {
            return Err(fail(
                "brush_stroke_no_target",
                "terrain apply needs a terrain entity that can take a stroke",
            ));
        };
        tool.paint_mask = false;
        tool.paint_density = brush == BRUSH_GRASS;
        tool.paint_scatter = brush == BRUSH_SCATTER;
        tool.pen_pressure = Some(points[0].pressure);
    }
    let started = crate::terrain_tool::begin_stroke(
        world,
        entity,
        Vec2::new(points[0].position.x, points[0].position.z),
        false,
    );
    if !started {
        restore_terrain_tool(world, saved);
        return Err(fail(
            "brush_stroke_no_target",
            "terrain apply needs a terrain entity that can take a stroke",
        ));
    }
    for point in points.iter().skip(1) {
        if let Some(mut tool) = world.get_resource_mut::<crate::terrain_tool::TerrainTool>() {
            tool.pen_pressure = Some(point.pressure);
        }
        crate::terrain_tool::continue_stroke(world, Vec2::new(point.position.x, point.position.z));
    }
    crate::terrain_tool::end_stroke(world);
    restore_terrain_tool(world, saved);
    Ok(true)
}

fn restore_terrain_tool(world: &mut World, saved: (bool, bool, bool, Option<f32>)) {
    let Some(mut tool) = world.get_resource_mut::<crate::terrain_tool::TerrainTool>() else {
        return;
    };
    tool.paint_mask = saved.0;
    tool.paint_density = saved.1;
    tool.paint_scatter = saved.2;
    tool.pen_pressure = saved.3;
}

/// Runtime hosts have no editor stroke bank.
#[must_use]
pub fn editor_not_running() -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        "editor_not_running",
        "Brush stroke settings require a running editor",
        "connect to a running editor; see book/agents/brush-stroke.md",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(position: Vec3, pressure: f32) -> InputPoint {
        InputPoint {
            position,
            pressure,
            starts_segment: false,
        }
    }

    #[test]
    fn legacy_spacing_matches_the_mesh_dab_numbers() {
        let points = [
            point(Vec3::ZERO, 0.0),
            point(Vec3::X, 1.0),
            InputPoint {
                position: Vec3::X * 10.0,
                pressure: 0.5,
                starts_segment: true,
            },
        ];
        let dabs = expand_legacy(&points, 0.5, MAX_DABS).expect("dabs");
        assert_eq!(dabs.len(), 4);
        assert_eq!(dabs[0], (Vec3::ZERO, 0.0));
        assert_eq!(dabs[1].0, Vec3::X * 0.5);
        assert!((dabs[1].1 - 0.5).abs() < 1.0e-6);
        assert_eq!(dabs[2].0, Vec3::X);
        assert_eq!(dabs[3].0, Vec3::X * 10.0);
    }

    #[test]
    fn stabilizer_smooths_a_fixed_jittery_path_into_even_dabs() {
        let mut points = Vec::new();
        for index in 0..40 {
            let x = index as f32 * 0.15;
            let noise = rand01(7, index, 0) - 0.5;
            points.push(point(Vec3::new(x, noise * 0.8, 0.0), 1.0));
        }
        let settings = StrokeSettings {
            stabilizer: 0.9,
            spacing: 0.1,
            ..Default::default()
        };
        let dabs = expand_dabs(&points, 1.0, 1.0, 0.25, settings, MAX_DABS).expect("dabs");
        assert!(dabs.len() > 4, "the path produced dabs");
        let gaps: Vec<f32> = dabs
            .windows(2)
            .map(|pair| pair[0].position.distance(pair[1].position))
            .collect();
        let body = &gaps[..gaps.len() - 1];
        for gap in body {
            assert!((gap - 0.1).abs() < 1.0e-3, "dab spacing {gap} is not 0.1");
        }
        assert!(gaps.last().copied().unwrap_or(0.0) <= 0.1 + 1.0e-3);
        let input_dev = points.iter().map(|p| p.position.y.abs()).sum::<f32>() / points.len() as f32;
        let dab_dev = dabs.iter().map(|d| d.position.y.abs()).sum::<f32>() / dabs.len() as f32;
        assert!(
            dab_dev < input_dev,
            "stabilized deviation {dab_dev} is not under the input {input_dev}"
        );
    }

    #[test]
    fn mirror_x_emits_the_mirrored_dab() {
        let settings = StrokeSettings {
            mirror_x: true,
            ..Default::default()
        };
        let dabs = expand_dabs(
            &[point(Vec3::new(2.0, 0.5, -0.25), 1.0)],
            1.0,
            1.0,
            0.25,
            settings,
            MAX_DABS,
        )
        .expect("dabs");
        assert_eq!(dabs.len(), 2);
        assert_eq!(dabs[0].position, Vec3::new(2.0, 0.5, -0.25));
        assert_eq!(dabs[1].position, Vec3::new(-2.0, 0.5, -0.25));
    }

    #[test]
    fn radial_copies_are_evenly_turned_about_y() {
        let settings = StrokeSettings {
            radial_count: 4,
            radial_axis: 1,
            ..Default::default()
        };
        let dabs = expand_dabs(&[point(Vec3::X, 1.0)], 1.0, 1.0, 0.25, settings, MAX_DABS).expect("dabs");
        assert_eq!(dabs.len(), 4);
        for dab in &dabs {
            assert!((dab.position.length() - 1.0).abs() < 1.0e-5);
            assert!(dab.position.y.abs() < 1.0e-5);
        }
        let mut angles: Vec<f32> = dabs
            .iter()
            .map(|dab| dab.position.z.atan2(dab.position.x))
            .collect();
        angles.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in angles.windows(2) {
            let step = pair[1] - pair[0];
            assert!((step - std::f32::consts::FRAC_PI_2).abs() < 1.0e-4, "step {step}");
        }
    }

    #[test]
    fn pressure_scales_radius_and_strength() {
        let sized = StrokeSettings {
            pressure_size: true,
            min_size: 0.05,
            ..Default::default()
        };
        let dabs = expand_dabs(&[point(Vec3::ZERO, 0.5)], 2.0, 1.0, 0.5, sized, MAX_DABS).expect("dabs");
        assert_eq!(dabs.len(), 1);
        let expected = 0.05 + (1.0 - 0.05) * 0.5;
        assert!((dabs[0].radius - 2.0 * expected).abs() < 1.0e-5);
        assert!((dabs[0].strength - 0.5).abs() < 1.0e-5);

        let strength_only = StrokeSettings {
            pressure_strength: true,
            ..Default::default()
        };
        let plain =
            expand_dabs(&[point(Vec3::ZERO, 0.5)], 2.0, 1.0, 0.5, strength_only, MAX_DABS).expect("dabs");
        assert!((plain[0].radius - 2.0).abs() < 1.0e-5);
        assert!((plain[0].strength - 0.5).abs() < 1.0e-5);
    }

    #[test]
    fn the_same_input_stream_repeats() {
        let settings = StrokeSettings {
            stabilizer: 0.4,
            jitter: 0.2,
            mirror_z: true,
            radial_count: 3,
            ..Default::default()
        };
        let points: Vec<InputPoint> = (0..12)
            .map(|index| {
                point(
                    Vec3::new(index as f32 * 0.3, rand01(3, index, 2), 0.1),
                    0.4 + (index as f32 * 0.05),
                )
            })
            .collect();
        let once = expand_dabs(&points, 1.5, 0.8, 0.4, settings, MAX_DABS).expect("once");
        let twice = expand_dabs(&points, 1.5, 0.8, 0.4, settings, MAX_DABS).expect("twice");
        assert_eq!(once, twice);
    }

    #[test]
    fn lazy_mouse_trails_then_finishes_on_the_last_sample() {
        let settings = StrokeSettings {
            lazy: 1.5,
            spacing: 0.0,
            ..Default::default()
        };
        let points: Vec<InputPoint> = (0..5)
            .map(|index| point(Vec3::new(index as f32, 0.0, 0.0), 1.0))
            .collect();
        let dabs = expand_dabs(&points, 1.0, 1.0, 0.0, settings, MAX_DABS).expect("dabs");
        assert!(dabs.iter().any(|dab| (dab.position.x - 0.5).abs() < 1.0e-4));
        let last = dabs.last().expect("last");
        assert!((last.position.x - 4.0).abs() < 1.0e-4);
    }

    #[test]
    fn defaults_are_passthrough_and_unknown_fields_clamp() {
        assert!(StrokeSettings::default().is_passthrough());
        let mut settings = StrokeSettings {
            stabilizer: 0.2,
            ..Default::default()
        };
        assert!(!settings.is_passthrough());
        settings.stabilizer = 4.0;
        assert!((settings.sanitized().stabilizer - MAX_STABILIZER).abs() < 1.0e-6);
    }

    #[test]
    fn agent_methods_round_trip_settings_and_a_scripted_stroke() {
        let mut world = World::new();
        let unknown = brush_stroke_state(&mut world, &json!({"brush": "nope"})).expect_err("unknown brush");
        assert_eq!(
            unknown
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("brush_stroke_unknown")
        );
        let set = brush_stroke_set(
            &mut world,
            &json!({"brush": "mesh_paint", "stabilizer": 0.5, "mirror_x": true}),
        )
        .expect("set");
        assert_eq!(set["settings"]["stabilizer"], json!(0.5));
        assert_eq!(set["settings"]["mirror_x"], json!(true));
        let state = brush_stroke_state(&mut world, &json!({"brush": "mesh_paint"})).expect("state");
        assert_eq!(state["brushes"]["mesh_paint"]["mirror_x"], json!(true));
        let stroke = brush_stroke(
            &mut world,
            &json!({
                "brush": "mesh_paint",
                "points": [[2.0, 0.0, 0.0]],
                "radius": 1.0,
                "strength": 1.0,
                "apply": false
            }),
        )
        .expect("stroke");
        let dabs = stroke["dabs"].as_array().expect("dabs");
        assert_eq!(dabs.len(), 2);
        assert_eq!(stroke["applied"], json!(false));
        let missing = brush_stroke(
            &mut world,
            &json!({"brush": "mesh_paint", "points": [[0.0, 0.0, 0.0]], "apply": true}),
        )
        .expect_err("no target");
        assert_eq!(
            missing
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str),
            Some("brush_stroke_no_target")
        );
    }

    #[test]
    fn live_mirror_emits_each_copy_once() {
        let mut world = World::new();
        let settings = StrokeSettings {
            mirror_x: true,
            spacing: 0.0,
            ..Default::default()
        };
        assert!(store_settings(&mut world, BRUSH_TERRAIN, settings));
        begin_live(&mut world, BRUSH_TERRAIN, Vec2::new(1.0, 0.0), 1.0, 1.0, 0.25);
        let step = take_advance(&mut world, BRUSH_TERRAIN, Vec2::new(2.0, 0.0), 1.0);
        let PathStep::Resampled { segments } = step else {
            panic!("expected a resampled step");
        };
        assert_eq!(segments.len(), 2, "mirror copies the segment once: {segments:?}");
    }

    #[test]
    fn stroke_method_names_are_the_protocol_names() {
        assert_eq!(
            regia_agent::schema::BRUSH_STROKE_STATE.name,
            "editor.brush_stroke_state"
        );
        assert_eq!(
            regia_agent::schema::BRUSH_STROKE_SET.name,
            "editor.brush_stroke_set"
        );
        assert_eq!(regia_agent::schema::BRUSH_STROKE.name, "editor.brush_stroke");
    }

    #[test]
    fn a_stroke_without_pressure_strength_keeps_its_strength() {
        let mut world = World::new();
        brush_stroke_set(
            &mut world,
            &json!({ "brush": "mesh_paint", "pressure_strength": false }),
        )
        .expect("set");
        let out = brush_stroke(
            &mut world,
            &json!({ "brush": "mesh_paint", "points": [[0.0, 0.0, 0.0]], "pressures": [0.25], "strength": 1.0 }),
        )
        .expect("stroke");
        assert_eq!(out["dabs"][0]["strength"], json!(1.0), "{out}");
    }
}
