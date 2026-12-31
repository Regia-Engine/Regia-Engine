// SPDX-License-Identifier: MIT
// Portions ported from Wicked Engine (https://github.com/turanszkij/WickedEngine, commit d801e9eab2),
// Copyright (c) 2026 Turánszki János, MIT licence.
// src/shaders equivalent: shaders/wetmap_updateCS.hlsl and excerpts/wetmap_refresh.cpp.
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
// EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
// IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE
// OR OTHER DEALINGS IN THE SOFTWARE.
//! Wetness that follows moving water and dries over time (ADR-16544).
//!
//! The film lives in [`crate::sand_wet::WetnessMask::wetness`], the same buffer shoreline sand uses.
//! [`crate::wave_wet::step_wave_wet`] is the beach driver. [`crate::sand_wet::step_wetness`] remains the
//! shore fallback and, if called later, replaces the film with reach-or-exponential drying.
//!
//! This buffer is render-only. It is never written back into [`crate::SwashSim`].
//! A lockstep or networked rule that needs wetness reads [`crate::wave_wet::gameplay_wetness`],
//! which samples [`crate::SwashWetnessMask`] only. Local effects can read the film the game steps
//! around the camera ([`crate::wave_wet_live::WaveWetLive::sample`]).
//!
//! The update is Wicked Engine's wetmap step, rewritten. Drying starts at 0.02 and is
//! multiplied by `lerp(4, 1, saturate(normal.y) ^ 8)`, so a flat normal dries at 0.02
//! and a steep one up to four times faster. Water coverage uses
//! `smoothstep(0, 1.4, 1 - exp(-depth / soften))` divided by `smoothstep(0, 1.4, 1)`,
//! so deep water is 1 and the waterline stays a soft fade. Blend factors are clamped
//! to `0..=1`. While depth is positive, rain does not pull the film back down.
//! After the memory update the film is `max(memory, saturate(weather) * saturate(occlusion))`,
//! so precipitation and the existing weather wetness share one buffer. Occlusion 0 is a roof.

use std::path::Path;

use crate::sand_wet::{
    ROCK_BAND_M, SandWetError, ShadeSample, SwashWetnessWrite, WetnessMask, WetnessWriter, footprint_at,
    shade_rock, shade_sand, write_png,
};
use crate::water_body::SWASH_WETNESS_THRESHOLD;
use crate::{SwashSim, SwashWetnessMask};

/// Base drying fraction per second on flat ground (`normal.y == 1`).
pub const DRY_BASE: f32 = 0.02;
/// Wicked's slope multiplier at a vertical normal (`normal.y == 0`).
pub const DRY_SLOPE_MAX: f32 = 4.0;
/// Soften length of the waterline fade, in metres. Wicked's mesh length is `radius / 100`.
pub const SHORE_SOFTEN_M: f32 = 0.25;
/// Upper edge of the waterline smoothstep. The raw deep-water value is `smoothstep(0, this, 1)`.
pub const SHORE_EDGE: f32 = 1.4;
/// Rain blend rate. The lerp factor is `saturate(dt * this)`.
pub const RAIN_BLEND_PER_S: f32 = 0.5;
/// Per-vertex storage. One float per instance cannot hold a wet base and a dry crown.
pub const MESH_WET_STORAGE: &str = "per-vertex";

/// Compute shader paired with [`step_point`]. Listed in [`crate::gpu::shader_sources`].
pub const WAVE_WET_WGSL: &str = include_str!("gpu/wave_wet.wgsl");

/// Uniform layout mirroring `Params` in `wave_wet.wgsl` (ADR-16544).
#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct WaveWetGpuParams {
    pub dt: f32,
    pub rain: f32,
    pub weather: f32,
    pub soften: f32,
}

const PLATE_W: u32 = 96;
const PLATE_H: u32 = 48;

/// Clock and weather for one wetness step. Slices live on [`WaveWetInput`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WetStep {
    /// Seconds since the previous film sample. `0` applies coverage without drying.
    pub dt_s: f32,
    /// Precipitation amount. Any value `> 0` opens the rain branch. `0` does not.
    pub rain: f32,
    /// Existing weather wetness, merged with `max` after the memory update. Clamped to `0..=1`.
    pub weather: f32,
    /// Waterline e-folding length, in metres. Wicked uses the mesh radius divided by 100.
    pub soften_m: f32,
}

impl Default for WetStep {
    fn default() -> Self {
        Self {
            dt_s: 1.0 / 60.0,
            rain: 0.0,
            weather: 0.0,
            soften_m: SHORE_SOFTEN_M,
        }
    }
}

impl WetStep {
    fn valid(self) -> bool {
        self.dt_s.is_finite()
            && self.dt_s >= 0.0
            && self.rain.is_finite()
            && self.rain >= 0.0
            && self.weather.is_finite()
            && (0.0..=1.0).contains(&self.weather)
            && self.soften_m.is_finite()
            && self.soften_m > 0.0
    }
}

/// Per-texel inputs for [`step_wave_wet`]. A missing slice uses the documented default.
#[derive(Clone, Copy, Debug)]
pub struct WaveWetInput<'a> {
    /// Simulation time stored on the mask, in seconds.
    pub time_s: f32,
    /// Step settings.
    pub step: WetStep,
    /// Water depth in metres. Missing means the texel is not covered.
    pub depth_m: Option<&'a [f32]>,
    /// Geometric `normal.y`. Missing means flat ground (`1`).
    pub normal_y: Option<&'a [f32]>,
    /// Precipitation occlusion, `1` in the rain and `0` under a roof. Missing means exposed.
    pub occlusion: Option<&'a [f32]>,
}

/// One moving-water step of the wetness film.
///
/// `depth_m`, `normal_y` and `occlusion`, when present, match the mask length.
/// A non-finite sample, a bad [`WetStep`], or a broken mask returns before any texel changes.
/// The function does not read or write a [`SwashSim`].
///
/// # Errors
///
/// [`SandWetError::Size`] when a slice length disagrees with the mask.
/// [`SandWetError::BadParams`] when the clock, the step, or a sample is non-finite,
/// or a weather or occlusion value lies outside `0..=1`.
pub fn step_wave_wet(mask: &mut WetnessMask, input: &WaveWetInput<'_>) -> Result<(), SandWetError> {
    let _span = tracing::info_span!("wave_wet_step").entered();
    if !input.time_s.is_finite() || !input.step.valid() || !mask_ok(mask) {
        return Err(SandWetError::BadParams);
    }
    let n = mask.len();
    check_lane(input.depth_m, n)?;
    check_lane(input.normal_y, n)?;
    check_lane(input.occlusion, n)?;
    if let Some(values) = input.depth_m
        && values.iter().any(|v| !v.is_finite())
    {
        return Err(SandWetError::BadParams);
    }
    if let Some(values) = input.normal_y
        && values.iter().any(|v| !v.is_finite())
    {
        return Err(SandWetError::BadParams);
    }
    if let Some(values) = input.occlusion
        && values.iter().any(|v| !v.is_finite() || !(0.0..=1.0).contains(v))
    {
        return Err(SandWetError::BadParams);
    }

    let mut covered = false;
    for i in 0..n {
        let depth = lane(input.depth_m, i, 0.0);
        let normal_y = lane(input.normal_y, i, 1.0);
        let occlusion = lane(input.occlusion, i, 1.0);
        if depth > 0.0 {
            covered = true;
        }
        let previous = mask.wetness[i];
        let next = step_point(previous, depth, normal_y, occlusion, input.step);
        if depth > 0.0 || next > previous {
            mask.last_wet_s[i] = input.time_s;
        }
        mask.reach[i] = if depth > 0.0 {
            shore_cover(depth, input.step.soften_m)
        } else {
            0.0
        };
        mask.wetness[i] = next;
    }
    if covered {
        mask.writer = WetnessWriter::Swash;
    }
    mask.time_s = input.time_s;
    Ok(())
}

/// One texel of the wetness film.
///
/// Order: water coverage (`depth_m > 0`) raises the film to [`shore_cover`] and skips drying;
/// otherwise rain lerps toward the occlusion target; otherwise the film lerps toward 0 by
/// [`drying_rate`]. The weather term is then `max`'d in. Non-finite inputs collapse to a
/// dry, flat, exposed step rather than a NaN.
#[must_use]
pub fn step_point(current: f32, depth_m: f32, normal_y: f32, occlusion: f32, step: WetStep) -> f32 {
    let mut value = if current.is_finite() {
        current.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let depth = if depth_m.is_finite() { depth_m } else { 0.0 };
    let soften = if step.soften_m.is_finite() && step.soften_m > 1.0e-4 {
        step.soften_m
    } else {
        SHORE_SOFTEN_M
    };
    let dt = if step.dt_s.is_finite() {
        step.dt_s.max(0.0)
    } else {
        0.0
    };
    let normal_y = if normal_y.is_finite() {
        normal_y.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let occlusion = if occlusion.is_finite() {
        occlusion.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let rain = if step.rain.is_finite() { step.rain } else { 0.0 };
    let weather = if step.weather.is_finite() {
        step.weather.clamp(0.0, 1.0)
    } else {
        0.0
    };

    if depth > 0.0 {
        value = value.max(shore_cover(depth, soften));
    } else if rain > 0.0 {
        let target_raw = smoothstep(0.0, SHORE_EDGE, occlusion.sqrt());
        let asymptote = shore_asymptote();
        let target = if asymptote > 0.0 {
            (target_raw / asymptote).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let blend = (dt * RAIN_BLEND_PER_S).clamp(0.0, 1.0);
        value += (target - value) * blend;
    } else {
        let blend = (dt * drying_rate(normal_y)).clamp(0.0, 1.0);
        value *= 1.0 - blend;
    }
    value = value.max(weather * occlusion);
    value.clamp(0.0, 1.0)
}

/// Waterline coverage in `0..=1`. Deep water is 1. Non-positive depth is 0.
#[must_use]
pub fn shore_cover(depth_m: f32, soften_m: f32) -> f32 {
    // NaN and non-positive depth are dry. `<=` alone is false for NaN.
    if !depth_m.is_finite() || depth_m <= 0.0 {
        return 0.0;
    }
    let soften = if soften_m.is_finite() && soften_m > 1.0e-4 {
        soften_m
    } else {
        SHORE_SOFTEN_M
    };
    let shore = (-depth_m / soften).exp().clamp(0.0, 1.0);
    let raw = smoothstep(0.0, SHORE_EDGE, 1.0 - shore);
    let asymptote = shore_asymptote();
    if asymptote <= 0.0 {
        return 0.0;
    }
    (raw / asymptote).clamp(0.0, 1.0)
}

/// `smoothstep(0, SHORE_EDGE, 1)`, the raw value the fade is scaled by so deep water is 1.
#[must_use]
pub fn shore_asymptote() -> f32 {
    smoothstep(0.0, SHORE_EDGE, 1.0)
}

/// Drying fraction per second. `normal.y` of 1 is [`DRY_BASE`]; smaller values dry faster.
#[must_use]
pub fn drying_rate(normal_y: f32) -> f32 {
    drying_rate_with(DRY_BASE, DRY_SLOPE_MAX, normal_y)
}

/// [`drying_rate`] with a material's own rate on flat ground and its own speed-up on a vertical
/// face ([`crate::wave_wet_live::WetRates`]).
#[must_use]
pub fn drying_rate_with(flat_per_s: f32, vertical: f32, normal_y: f32) -> f32 {
    let shaped = normal_y.clamp(0.0, 1.0).powi(8);
    flat_per_s * (vertical + (1.0 - vertical) * shaped)
}

/// `normal.y` of a slope whose grade is `deg` degrees from horizontal.
///
/// A 30 degree slope has `normal.y = cos(30°)`. A non-finite angle is treated as flat.
#[must_use]
pub fn normal_y_from_slope_deg(deg: f32) -> f32 {
    if !deg.is_finite() {
        return 1.0;
    }
    deg.to_radians().cos().clamp(0.0, 1.0)
}

/// Depth the film should see: the swash column, or how far an open-water surface stands
/// above the ground, whichever is greater. A missing surface contributes 0.
#[must_use]
pub fn cover_depth(swash_depth_m: f32, ground_y: f32, open_surface_y: Option<f32>) -> f32 {
    let swash = if swash_depth_m.is_finite() {
        swash_depth_m.max(0.0)
    } else {
        0.0
    };
    let open = match open_surface_y {
        Some(y) if y.is_finite() && ground_y.is_finite() => (y - ground_y).max(0.0),
        _ => 0.0,
    };
    swash.max(open)
}

/// Shallow-water depth `h` from a swash sim (`state[i][0]`), not the sim's wetness channel.
#[must_use]
pub fn swash_depths(sim: &SwashSim) -> Vec<f32> {
    sim.state().iter().map(|cell| cell[0]).collect()
}

/// Reach stamp for [`crate::sand_wet::step_wetness`] from swash depth.
///
/// Reach is [`shore_cover`] of the water column, not the sim's already-dried wetness.
/// A last-wet time of `-1` (never wet) becomes [`f32::NEG_INFINITY`].
///
/// # Errors
///
/// [`SandWetError::Size`] when the sim stores no cells.
pub fn stamp_from_swash(sim: &SwashSim, generation: u64) -> Result<SwashWetnessWrite, SandWetError> {
    let state = sim.state();
    let wetness = sim.wetness();
    if state.is_empty() || wetness.len() != state.len() {
        return Err(SandWetError::Size);
    }
    let mut reach = Vec::with_capacity(state.len());
    let mut last_wet_s = Vec::with_capacity(state.len());
    for (cell, wet) in state.iter().zip(wetness.iter()) {
        let depth = cell[0];
        reach.push(if depth >= SWASH_WETNESS_THRESHOLD {
            shore_cover(depth, SHORE_SOFTEN_M)
        } else {
            0.0
        });
        last_wet_s.push(if wet[1] < 0.0 { f32::NEG_INFINITY } else { wet[1] });
    }
    Ok(SwashWetnessWrite {
        generation,
        wetness: reach,
        last_wet_s,
    })
}

/// Gameplay wetness at a world position. This reads the deterministic swash mask only.
#[must_use]
pub fn gameplay_wetness(mask: &SwashWetnessMask, x: f32, z: f32) -> Option<f32> {
    mask.sample_cpu(x, z).map(|sample| sample.wetness)
}

/// `tiles.z` for a beach water height. `0` means the beach shade is off.
///
/// The shader decodes `water_y = tiles.z - 1000`. A still-water height of `-1000`
/// would encode as 0 and is rejected here so it cannot look like "beach off" by accident.
/// Callers keep sea level above `-999`.
#[must_use]
pub fn beach_water_encode(water_y: Option<f32>) -> f32 {
    match water_y {
        Some(y) if y.is_finite() && (y + 1000.0).abs() > 1.0e-3 => y + 1000.0,
        _ => 0.0,
    }
}

/// Inverse of [`beach_water_encode`]. `0` and non-finite values are off.
#[must_use]
pub fn beach_water_decode(encoded: f32) -> Option<f32> {
    if encoded == 0.0 || !encoded.is_finite() {
        None
    } else {
        Some(encoded - 1000.0)
    }
}

/// Bytes and water tests for the two mesh layouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WetStorageCost {
    /// Vertices in the mesh.
    pub vertex_count: u32,
    /// Instances that would share one wetness value.
    pub instance_count: u32,
    /// `4 * vertex_count`.
    pub per_vertex_bytes: u64,
    /// `4 * instance_count`.
    pub per_instance_bytes: u64,
    /// One depth test per vertex.
    pub per_vertex_water_tests: u32,
    /// One depth test per instance.
    pub per_instance_water_tests: u32,
}

/// Storage arithmetic for a mesh. The beach uses [`MESH_WET_STORAGE`] (per vertex).
#[must_use]
pub fn storage_cost(vertex_count: u32, instance_count: u32) -> WetStorageCost {
    WetStorageCost {
        vertex_count,
        instance_count,
        per_vertex_bytes: u64::from(vertex_count).saturating_mul(4),
        per_instance_bytes: u64::from(instance_count).saturating_mul(4),
        per_vertex_water_tests: vertex_count,
        per_instance_water_tests: instance_count,
    }
}

/// Per-vertex wetness film for a rock or prop. Terrain stays on [`WetnessMask`].
#[derive(Clone, Debug, PartialEq)]
pub struct MeshWetStore {
    /// Displayed wetness, one float per vertex, parallel to the position buffer.
    pub vertex_wet: Vec<f32>,
}

impl MeshWetStore {
    /// An empty store. The first [`step_mesh_wet`] sizes it to the position buffer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            vertex_wet: Vec::new(),
        }
    }
}

impl Default for MeshWetStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Inputs for one mesh wetness step.
#[derive(Clone, Copy, Debug)]
pub struct MeshWetInput<'a> {
    /// World positions, metres.
    pub positions: &'a [[f32; 3]],
    /// Still-water height, metres.
    pub water_y: f32,
    /// Terrain film sampled by world XZ for the wet band.
    pub mask: &'a WetnessMask,
    /// Per-vertex `normal.y`. Empty means flat. One value is broadcast.
    pub normal_y: &'a [f32],
    /// Precipitation occlusion for the whole mesh.
    pub occlusion: f32,
    /// Step settings.
    pub step: WetStep,
}

/// Advance per-vertex wetness.
///
/// A vertex below `water_y` takes [`shore_cover`] of that depth. Every vertex also takes
/// the terrain film at its XZ, faded out across [`ROCK_BAND_M`] above the waterline, so a
/// rock base follows the ground and the crown does not. The same dry and rain rules as
/// [`step_point`] then run. An empty store is sized to `positions`.
///
/// # Errors
///
/// [`SandWetError::Size`] when the store or `normal_y` length disagrees with `positions`.
/// [`SandWetError::BadParams`] when a position, the water height, or the step is non-finite.
pub fn step_mesh_wet(store: &mut MeshWetStore, input: &MeshWetInput<'_>) -> Result<(), SandWetError> {
    let _span = tracing::info_span!("wave_wet_mesh").entered();
    if input.positions.is_empty() || !input.step.valid() || !input.water_y.is_finite() {
        return Err(SandWetError::BadParams);
    }
    if !(input.occlusion.is_finite() && (0.0..=1.0).contains(&input.occlusion)) {
        return Err(SandWetError::BadParams);
    }
    if input.positions.iter().any(|p| !p.iter().all(|c| c.is_finite())) {
        return Err(SandWetError::BadParams);
    }
    if store.vertex_wet.is_empty() {
        store.vertex_wet.resize(input.positions.len(), 0.0);
    } else if store.vertex_wet.len() != input.positions.len() {
        return Err(SandWetError::Size);
    }
    if !(input.normal_y.is_empty()
        || input.normal_y.len() == 1
        || input.normal_y.len() == input.positions.len())
    {
        return Err(SandWetError::Size);
    }
    if input.normal_y.iter().any(|v| !v.is_finite()) {
        return Err(SandWetError::BadParams);
    }

    for (i, position) in input.positions.iter().enumerate() {
        let normal_y = if input.normal_y.is_empty() {
            1.0
        } else if input.normal_y.len() == 1 {
            input.normal_y[0]
        } else {
            input.normal_y[i]
        };
        let submerged = (input.water_y - position[1]).max(0.0);
        let fade = 1.0 - smoothstep(0.0, ROCK_BAND_M, (position[1] - input.water_y).max(0.0));
        let ground = input.mask.sample(position[0], position[2]) * fade;
        let current = store.vertex_wet[i].max(ground);
        // Water over the vertex wets it by its depth. Damp ground beside it is a coverage, not a
        // depth. Either one skips drying and rain for this step, matching water on the terrain.
        let stepped = if submerged > 0.0 || ground > 0.0 {
            step_point(
                current,
                submerged,
                normal_y,
                input.occlusion,
                WetStep {
                    rain: 0.0,
                    dt_s: 0.0,
                    ..input.step
                },
            )
        } else {
            step_point(current, 0.0, normal_y, input.occlusion, input.step)
        };
        store.vertex_wet[i] = stepped;
    }
    Ok(())
}

/// RGBA8 cover image. B is the wetness byte. R and G stay 0 so snow and sand covers are untouched.
/// Width and height are the mask size; both are at least 2 on a beach mask.
///
/// # Errors
///
/// [`SandWetError::Size`] when the mask is smaller than 2 on a side or its buffers disagree.
pub fn cover_image(mask: &WetnessMask) -> Result<(u32, u32, Vec<u8>), SandWetError> {
    if !mask_ok(mask) || mask.width < 2 || mask.depth < 2 {
        return Err(SandWetError::Size);
    }
    let mut rgba = vec![0u8; mask.len() * 4];
    for (i, wet) in mask.wetness.iter().enumerate() {
        rgba[i * 4 + 2] = byte(*wet);
        rgba[i * 4 + 3] = 255;
    }
    Ok((mask.width, mask.depth, rgba))
}

/// One beach plate: name, size, and straight RGBA8.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProofPlate {
    /// File stem, without `.png`.
    pub name: &'static str,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Row-major RGBA8.
    pub rgba: Vec<u8>,
}

/// Dry beach, a run-up, three drying frames, and wet rock bases.
#[must_use]
pub fn proof_plates() -> Vec<ProofPlate> {
    let dry = plate_mask();
    let dry_plate = sand_plate("dry-beach", &dry, false);

    let mut runup = plate_mask();
    let runup_depth = band_depth(runup.width, runup.depth, 2.0);
    let _ = step_wave_wet(&mut runup, &filled(&runup_depth, 1.0, 0.2));
    let runup_plate = sand_plate("run-up", &runup, true);

    let mut drying = plate_mask();
    let full = vec![2.0f32; drying.len()];
    let _ = step_wave_wet(&mut drying, &filled(&full, 1.0, 0.05));
    let drying_0 = sand_plate("drying-0", &drying, false);
    let normals = slope_normals(drying.width, drying.depth);
    let _ = step_wave_wet(&mut drying, &with_normals(&normals, 30.0));
    let drying_1 = sand_plate("drying-1", &drying, false);
    let _ = step_wave_wet(&mut drying, &with_normals(&normals, 30.0));
    let drying_2 = sand_plate("drying-2", &drying, false);

    vec![dry_plate, runup_plate, drying_0, drying_1, drying_2, rock_plate()]
}

/// Write [`proof_plates`] as PNG files named `{stem}.png`.
///
/// # Errors
///
/// [`SandWetError::Io`] when a file cannot be created.
pub fn write_proofs(dir: &Path) -> Result<(), SandWetError> {
    std::fs::create_dir_all(dir).map_err(|err| SandWetError::Io(err.to_string()))?;
    for plate in proof_plates() {
        let path = dir.join(format!("{}.png", plate.name));
        write_png(&path, plate.width, plate.height, &plate.rgba)?;
    }
    Ok(())
}

fn plate_mask() -> WetnessMask {
    WetnessMask::try_new(0.0, 0.0, 0.05, PLATE_W, PLATE_H, 120.0).unwrap_or_else(|_| WetnessMask::beach())
}

fn filled<'a>(depth: &'a [f32], time_s: f32, dt: f32) -> WaveWetInput<'a> {
    WaveWetInput {
        time_s,
        step: WetStep {
            dt_s: dt,
            ..WetStep::default()
        },
        depth_m: Some(depth),
        normal_y: None,
        occlusion: None,
    }
}

fn with_normals(normal_y: &[f32], dt: f32) -> WaveWetInput<'_> {
    WaveWetInput {
        time_s: dt,
        step: WetStep {
            dt_s: dt,
            ..WetStep::default()
        },
        depth_m: None,
        normal_y: Some(normal_y),
        occlusion: None,
    }
}

fn band_depth(width: u32, height: u32, deep: f32) -> Vec<f32> {
    let mut depth = vec![0.0; (width as usize) * (height as usize)];
    let rows = (height * 2 / 5).max(1);
    for j in 0..rows {
        for i in 0..width {
            depth[j as usize * width as usize + i as usize] = deep;
        }
    }
    depth
}

fn slope_normals(width: u32, height: u32) -> Vec<f32> {
    let steep = normal_y_from_slope_deg(30.0);
    let mut out = vec![1.0; (width as usize) * (height as usize)];
    for j in 0..height as usize {
        for i in 0..width as usize {
            if i >= width as usize / 2 {
                out[j * width as usize + i] = steep;
            }
        }
    }
    out
}

fn sand_plate(name: &'static str, mask: &WetnessMask, footprints: bool) -> ProofPlate {
    let water_y = 0.0;
    let print = footprint_at(1.2, 0.0, 0.4, 0.4, mask.sample(1.2, 0.4));
    let mut rgba = vec![0u8; mask.len() * 4];
    for j in 0..mask.depth {
        for i in 0..mask.width {
            let x = mask.origin_x + (i as f32 + 0.5) * mask.cell_m;
            let z = mask.origin_z + (j as f32 + 0.5) * mask.cell_m;
            let wet = mask.sample(x, z);
            let mut albedo = shade_sand(x, 0.0, z, wet, water_y).albedo;
            if footprints && inside_print(x, z, print.center, print.yaw, print.half_u, print.half_v) {
                albedo = print.albedo;
            }
            let index = (j as usize * mask.width as usize + i as usize) * 4;
            rgba[index] = byte(albedo[0]);
            rgba[index + 1] = byte(albedo[1]);
            rgba[index + 2] = byte(albedo[2]);
            rgba[index + 3] = 255;
        }
    }
    ProofPlate {
        name,
        width: mask.width,
        height: mask.depth,
        rgba,
    }
}

fn rock_plate() -> ProofPlate {
    let width = 64u32;
    let height = 96u32;
    let water_y = 0.0;
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];
    for j in 0..height {
        // Row 0 is 0.6 m above the water. The last row is 0.6 m below, so the
        // 0.25 m green band sits on the middle rows.
        let y = 0.6 - (j as f32 + 0.5) / height as f32 * 1.2;
        let sample: ShadeSample = shade_rock(y, 1.0, water_y);
        for i in 0..width {
            let index = (j as usize * width as usize + i as usize) * 4;
            rgba[index] = byte(sample.albedo[0]);
            rgba[index + 1] = byte(sample.albedo[1]);
            rgba[index + 2] = byte(sample.albedo[2]);
            rgba[index + 3] = 255;
        }
    }
    ProofPlate {
        name: "wet-rock-bases",
        width,
        height,
        rgba,
    }
}

fn inside_print(x: f32, z: f32, center: [f32; 3], yaw: f32, half_u: f32, half_v: f32) -> bool {
    let dx = x - center[0];
    let dz = z - center[2];
    let (sin, cos) = yaw.sin_cos();
    let u = dx * cos + dz * sin;
    let v = -dx * sin + dz * cos;
    let hu = half_u.max(1.0e-4);
    let hv = half_v.max(1.0e-4);
    (u / hu) * (u / hu) + (v / hv) * (v / hv) <= 1.0
}

fn mask_ok(mask: &WetnessMask) -> bool {
    let n = mask.len();
    n > 0 && mask.wetness.len() == n && mask.last_wet_s.len() == n && mask.reach.len() == n
}

fn check_lane(values: Option<&[f32]>, n: usize) -> Result<(), SandWetError> {
    if let Some(values) = values
        && values.len() != n
    {
        return Err(SandWetError::Size);
    }
    Ok(())
}

fn lane(values: Option<&[f32]>, index: usize, fallback: f32) -> f32 {
    values
        .and_then(|slice| slice.get(index))
        .copied()
        .unwrap_or(fallback)
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn byte(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::water_body::AnalyticBed;
    use crate::{SwashConfig, SwashWetnessSample};
    use std::sync::Arc;

    /// `Params`, the one bound struct of `wave_wet.wgsl`, matches naga's layout. The texel buffers
    /// are bare arrays, which the contract check does not list.
    #[test]
    fn shader_contract_covers_the_compute_structs() {
        let module = naga::front::wgsl::parse_str(WAVE_WET_WGSL).expect("wave_wet.wgsl parses");
        let rows: Vec<_> = crate::shader_contract_rows()
            .into_iter()
            .filter(|row| row.shader == "wave_wet.wgsl")
            .collect();
        assert_eq!(rows.len(), 1);
        let layouts = regia_render::shader_contract::struct_layouts(&module).expect("layouts");
        for row in &rows {
            let layout = layouts.get(row.wgsl_struct).expect("struct");
            assert_eq!(row.size, layout.size as usize, "{}", row.wgsl_struct);
            let members: Vec<_> = layout
                .members
                .iter()
                .map(|(name, offset)| (name.as_str(), *offset as usize))
                .collect();
            assert_eq!(row.members, members, "{}", row.wgsl_struct);
        }
        let report = regia_render::shader_contract::run_contract_ratchet(
            &[regia_render::shader_contract::ContractInput {
                file: "wave_wet.wgsl",
                module: &module,
            }],
            &rows,
            &[],
        );
        assert!(report.ok(), "{:?}", report.problems());
        assert_eq!(report.covered, 1);
    }

    fn grid(width: u32, depth: u32) -> WetnessMask {
        WetnessMask::try_new(0.0, 0.0, 0.25, width, depth, 120.0).expect("mask")
    }

    fn step_all(
        mask: &mut WetnessMask,
        depth: f32,
        normal_y: f32,
        occlusion: f32,
        step: WetStep,
        frames: u32,
    ) {
        let n = mask.len();
        let depths = vec![depth; n];
        let normals = vec![normal_y; n];
        let occ = vec![occlusion; n];
        for frame in 0..frames {
            step_wave_wet(
                mask,
                &WaveWetInput {
                    time_s: step.dt_s * (frame as f32 + 1.0),
                    step,
                    depth_m: Some(&depths),
                    normal_y: Some(&normals),
                    occlusion: Some(&occ),
                },
            )
            .expect("step");
        }
    }

    #[test]
    fn dry_beach_stays_dry() {
        let mut mask = grid(4, 4);
        step_all(&mut mask, 0.0, 1.0, 1.0, WetStep::default(), 8);
        assert_eq!(mask.mean_wetness(), 0.0);
        assert_eq!(mask.wet_cells(), 0);
    }

    #[test]
    fn runup_wets_then_dries() {
        let mut mask = grid(4, 4);
        step_all(
            &mut mask,
            2.0,
            1.0,
            1.0,
            WetStep {
                dt_s: 0.05,
                ..WetStep::default()
            },
            2,
        );
        assert!(mask.mean_wetness() > 0.95, "{}", mask.mean_wetness());
        let wet = mask.mean_wetness();
        step_all(
            &mut mask,
            0.0,
            1.0,
            1.0,
            WetStep {
                dt_s: 1.0,
                ..WetStep::default()
            },
            15,
        );
        assert!(mask.mean_wetness() < wet);
        assert!(mask.mean_wetness() > 0.0);
    }

    #[test]
    fn slope_dries_faster_than_flat() {
        let mut flat = grid(2, 2);
        let mut slope = grid(2, 2);
        let wet = WetStep {
            dt_s: 0.05,
            ..WetStep::default()
        };
        step_all(&mut flat, 2.0, 1.0, 1.0, wet, 1);
        step_all(&mut slope, 2.0, 1.0, 1.0, wet, 1);
        let dry = WetStep {
            dt_s: 1.0,
            ..WetStep::default()
        };
        step_all(&mut flat, 0.0, normal_y_from_slope_deg(0.0), 1.0, dry, 25);
        step_all(&mut slope, 0.0, normal_y_from_slope_deg(30.0), 1.0, dry, 25);
        assert!(
            slope.mean_wetness() < flat.mean_wetness(),
            "slope {} flat {}",
            slope.mean_wetness(),
            flat.mean_wetness()
        );
    }

    #[test]
    fn rain_under_a_roof_stays_dry() {
        let mut roof = grid(2, 2);
        let mut open = grid(2, 2);
        let step = WetStep {
            dt_s: 1.0,
            rain: 1.0,
            weather: 1.0,
            ..WetStep::default()
        };
        step_all(&mut roof, 0.0, 1.0, 0.0, step, 8);
        step_all(&mut open, 0.0, 1.0, 1.0, step, 8);
        assert_eq!(roof.mean_wetness(), 0.0);
        assert!(open.mean_wetness() > 0.9, "{}", open.mean_wetness());
    }

    #[test]
    fn weather_without_rain_uses_the_same_buffer() {
        let mut exposed = grid(2, 2);
        let mut roof = grid(2, 2);
        let step = WetStep {
            dt_s: 1.0,
            rain: 0.0,
            weather: 1.0,
            ..WetStep::default()
        };
        step_all(&mut exposed, 0.0, 1.0, 1.0, step, 1);
        step_all(&mut roof, 0.0, 1.0, 0.0, step, 1);
        assert_eq!(exposed.mean_wetness(), 1.0);
        assert_eq!(roof.mean_wetness(), 0.0);
    }

    #[test]
    fn render_step_does_not_write_the_sim() {
        let cfg = SwashConfig {
            strip_size: [4.0, 4.0],
            cell_size: 1.0,
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(|_x, _z| 0.5);
        let mut sim = SwashSim::new(cfg, &bed).expect("sim");
        sim.state_mut()[0][0] = 1.5;
        let before = sim.wetness().to_vec();
        let depths = swash_depths(&sim);
        let mut mask = grid(4, 4);
        assert_eq!(depths.len(), mask.len());
        step_wave_wet(
            &mut mask,
            &WaveWetInput {
                time_s: 1.0,
                step: WetStep {
                    dt_s: 0.05,
                    ..WetStep::default()
                },
                depth_m: Some(&depths),
                normal_y: None,
                occlusion: None,
            },
        )
        .expect("step");
        assert_eq!(sim.wetness(), before.as_slice());
        assert!(mask.wetness[0] > 0.9);
        assert_eq!(before[0][0], 0.0);
    }

    #[test]
    fn gameplay_reads_the_swash_mask_not_the_render_film() {
        let mut render = grid(2, 2);
        step_all(
            &mut render,
            2.0,
            1.0,
            1.0,
            WetStep {
                dt_s: 0.05,
                ..WetStep::default()
            },
            1,
        );
        assert!(render.sample(0.1, 0.1) > 0.9);
        let cells: Arc<[[f32; 2]]> = Arc::from([[0.2f32, 1.0], [0.2, 1.0]]);
        let swash = SwashWetnessMask {
            origin: [0.25, 0.0],
            yaw: 0.0,
            grid_size: [2, 1],
            cell_size: 1.0,
            sim_time_s: 2.0,
            format: wgpu::TextureFormat::Rg32Float,
            texture_view: None,
            cpu_cells: Some(cells),
        };
        let gameplay = gameplay_wetness(&swash, -0.5, 0.0).expect("sample");
        assert!((gameplay - 0.2).abs() < 1.0e-6, "{gameplay}");
        assert!((render.sample(-0.5, 0.0) - gameplay).abs() > 0.5 || render.sample(-0.5, 0.0) == 0.0);
        let _ = SwashWetnessSample {
            wetness: gameplay,
            last_wet_time_s: 1.0,
            seconds_since_wet: Some(1.0),
        };
    }

    #[test]
    fn stamp_maps_never_wet_to_negative_infinity() {
        let cfg = SwashConfig {
            strip_size: [4.0, 4.0],
            cell_size: 1.0,
            ..SwashConfig::default()
        };
        let bed = AnalyticBed::new(|_x, _z| 1.0);
        let sim = SwashSim::new(cfg, &bed).expect("sim");
        let stamp = stamp_from_swash(&sim, 3).expect("stamp");
        assert!(stamp.last_wet_s.iter().all(|t| *t == f32::NEG_INFINITY));
        assert!(stamp.wetness.iter().all(|w| *w == 0.0));
        assert_eq!(stamp.generation, 3);
    }

    #[test]
    fn shore_fade_is_soft_and_deep_water_is_one() {
        assert!(shore_cover(0.0, 0.25) == 0.0);
        assert!(shore_cover(2.0, 0.25) > 0.99);
        let edge = shore_cover(0.05, 0.25);
        assert!(edge > 0.0 && edge < shore_cover(0.5, 0.25));
    }

    #[test]
    fn open_water_adds_to_swash_depth() {
        assert_eq!(cover_depth(0.2, 0.0, Some(1.0)), 1.0);
        assert_eq!(cover_depth(0.4, 0.0, Some(0.1)), 0.4);
        assert_eq!(cover_depth(0.0, 1.0, Some(0.5)), 0.0);
        assert_eq!(cover_depth(0.3, 0.0, None), 0.3);
    }

    #[test]
    fn mesh_base_is_wet_and_crown_is_dry() {
        let mut mask = grid(4, 4);
        step_all(
            &mut mask,
            2.0,
            1.0,
            1.0,
            WetStep {
                dt_s: 0.05,
                ..WetStep::default()
            },
            1,
        );
        let positions = [[0.1, 0.0, 0.1], [0.1, 1.0, 0.1]];
        let mut store = MeshWetStore::new();
        step_mesh_wet(
            &mut store,
            &MeshWetInput {
                positions: &positions,
                water_y: 0.0,
                mask: &mask,
                normal_y: &[],
                occlusion: 1.0,
                step: WetStep {
                    dt_s: 0.0,
                    ..WetStep::default()
                },
            },
        )
        .expect("mesh");
        assert!(store.vertex_wet[0] > 0.9, "base {}", store.vertex_wet[0]);
        assert_eq!(store.vertex_wet[1], 0.0, "crown {}", store.vertex_wet[1]);
    }

    #[test]
    fn per_vertex_storage_is_the_measured_choice() {
        let cost = storage_cost(2048, 1);
        assert_eq!(cost.per_vertex_bytes, 8192);
        assert_eq!(cost.per_instance_bytes, 4);
        assert_eq!(cost.per_vertex_water_tests, 2048);
        assert_eq!(cost.per_instance_water_tests, 1);
        assert!(cost.per_vertex_bytes > cost.per_instance_bytes);
        assert_eq!(MESH_WET_STORAGE, "per-vertex");
    }

    #[test]
    fn beach_encode_rejects_the_off_sentinel() {
        assert_eq!(beach_water_encode(None), 0.0);
        assert_eq!(beach_water_encode(Some(0.0)), 1000.0);
        assert_eq!(beach_water_encode(Some(-1000.0)), 0.0);
        assert_eq!(beach_water_decode(1000.0), Some(0.0));
        assert_eq!(beach_water_decode(0.0), None);
    }

    #[test]
    fn terrain_shader_samples_the_merged_film() {
        let sources = crate::gpu::shader_sources();
        assert!(sources.iter().any(|(name, _)| *name == "sand_wet.wgsl"));
        assert!(sources.iter().any(|(name, _)| *name == "wave_wet.wgsl"));
        let terrain = sources
            .iter()
            .find(|(name, _)| *name == "terrain.wgsl")
            .map(|(_, source)| *source)
            .expect("terrain.wgsl");
        assert!(terrain.contains("material.tiles.z"));
        assert!(terrain.contains("colour = beach_albedo"));
        assert!(terrain.contains("fn beach_moist"));
        assert!(terrain.contains("fn beach_rock"));
        assert!(WAVE_WET_WGSL.contains("wave_wet_main"));
        let stripped = crate::gpu::without_ground_look(terrain);
        assert!(!stripped.contains("colour = beach_albedo"));
        assert!(stripped.contains("fn beach_moist"));
        assert!(stripped.contains("if (!beach_replaced)"));
        assert!(stripped.contains("let wetness = clamp(frame.sun_dir_wetness.w, 0.0, 1.0);"));
        assert!(!stripped.contains("cover_maps"));
    }

    #[test]
    fn plates_show_runup_drying_and_rock_bases() {
        let plates = proof_plates();
        assert!(plates.iter().any(|plate| plate.name == "dry-beach"));
        let runup = plates
            .iter()
            .find(|plate| plate.name == "run-up")
            .expect("run-up");
        let drying = plates
            .iter()
            .find(|plate| plate.name == "drying-2")
            .expect("drying");
        let rock = plates
            .iter()
            .find(|plate| plate.name == "wet-rock-bases")
            .expect("rock");
        let seaward = row_luma(runup, 0);
        let inland = row_luma(runup, runup.height - 1);
        assert!(seaward < inland, "seaward {seaward} inland {inland}");
        let left = half_luma(drying, false);
        let right = half_luma(drying, true);
        assert!(right > left, "slope {right} flat {left}");
        let crown = rock_row_green(rock, 0);
        let mid = rock.height / 2;
        let band = rock_row_green(rock, mid);
        assert!(band > crown, "band {band} crown {crown}");
    }

    #[test]
    fn proofs_write_in_a_temp_dir() {
        let dir = regia_test_utils::temp::unique_temp_dir("wave-wet");
        write_proofs(&dir).expect("png");
        assert!(dir.join("dry-beach.png").is_file());
        assert!(dir.join("run-up.png").is_file());
        assert!(dir.join("drying-2.png").is_file());
        assert!(dir.join("wet-rock-bases.png").is_file());
    }

    fn row_luma(plate: &ProofPlate, row: u32) -> f32 {
        let mut sum = 0u32;
        for i in 0..plate.width {
            let index = (row as usize * plate.width as usize + i as usize) * 4;
            sum += u32::from(plate.rgba[index]);
        }
        sum as f32 / plate.width as f32
    }

    fn half_luma(plate: &ProofPlate, right: bool) -> f32 {
        let mut sum = 0u32;
        let mut n = 0u32;
        let mid = plate.width / 2;
        for j in 0..plate.height {
            for i in 0..plate.width {
                let on_right = i >= mid;
                if on_right != right {
                    continue;
                }
                let index = (j as usize * plate.width as usize + i as usize) * 4;
                sum += u32::from(plate.rgba[index]);
                n += 1;
            }
        }
        sum as f32 / n as f32
    }

    fn rock_row_green(plate: &ProofPlate, row: u32) -> f32 {
        let mut sum = 0u32;
        for i in 0..plate.width {
            let index = (row as usize * plate.width as usize + i as usize) * 4 + 1;
            sum += u32::from(plate.rgba[index]);
        }
        sum as f32 / plate.width as f32
    }

    #[test]
    fn cover_image_puts_wetness_in_blue() {
        let mut mask = grid(2, 2);
        mask.wetness[0] = 1.0;
        let (w, h, rgba) = cover_image(&mask).expect("cover");
        assert_eq!((w, h), (2, 2));
        assert_eq!(rgba[2], 255);
        assert_eq!(rgba[0], 0);
        assert_eq!(rgba[6], 0);
    }

    /// A vertex above the water takes the ground film's own wetness, not the cover of water that
    /// many metres deep.
    #[test]
    fn damp_ground_gives_a_rock_its_own_wetness() {
        let mut mask = grid(4, 4);
        mask.wetness.fill(0.25);
        let positions = [[0.4, 0.0, 0.4]];
        let step = |store: &mut MeshWetStore, dt_s: f32| {
            step_mesh_wet(
                store,
                &MeshWetInput {
                    positions: &positions,
                    water_y: 0.0,
                    mask: &mask,
                    normal_y: &[],
                    occlusion: 1.0,
                    step: WetStep {
                        dt_s,
                        ..WetStep::default()
                    },
                },
            )
            .expect("mesh");
            store.vertex_wet[0]
        };
        let mut store = MeshWetStore::new();
        for dt_s in [0.0, 0.1, 1.0] {
            let wet = step(&mut store, dt_s);
            assert!((wet - 0.25).abs() < 1.0e-3, "dt {dt_s}: {wet}");
        }
        // A vertex already wetter than the ground keeps its wetness while the ground is damp.
        store.vertex_wet[0] = 0.8;
        assert!((step(&mut store, 1.0) - 0.8).abs() < 1.0e-3);
    }
}
