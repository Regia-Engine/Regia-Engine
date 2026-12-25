// SPDX-License-Identifier: MPL-2.0
//! Far-field canopy density clipmap (ADR-16450, Addendum B of ADR-16382).
//!
//! Models forest canopies beyond the cascaded shadow maps and irradiance probes as a
//! camera-centered toroidal leaf-area density clipmap with up to two levels:
//! - Level 0: `128 x 32 x 128` voxels at `4 m` (`512 m x 128 m x 512 m`).
//! - Level 1: `128 x 32 x 128` voxels at `16 m` (`2048 m x 512 m x 2048 m`).
//!
//! Resident voxel far proxies (HLOD scatter voxels and per-asset proxies) are splatted into the
//! density clipmap by inverting each voxel's turbid opacity (`alpha = 1 - exp(-0.5 L)` to leaf
//! area `L = -2 ln(1 - alpha)` times voxel face area). A derive pass integrates Beer–Lambert
//! sun transmittance (`T = exp(-0.5 * integral(rho ds))`) and six cosine-weighted upward
//! sky-visibility cones (`V`) using exact 3D DDA (Amanatides & Woo 1987), plus a per-column
//! mean leaf albedo (`rho_leaf`) and canopy-top sun transmittance (`T_top`) for the one-bounce
//! canopy indirect term.

pub(crate) mod gpu;

use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};

use crate::RenderProfilePreset;
use crate::visbuffer::VoxelFarProxy;

/// Horizontal voxel count per axis of each clipmap level.
pub const CANOPY_CLIPMAP_XZ: u32 = 128;
/// Vertical voxel count of each clipmap level.
pub const CANOPY_CLIPMAP_Y: u32 = 32;
/// Voxel edge length of level 0 (near), meters.
pub const CANOPY_LEVEL0_CELL_M: f32 = 4.0;
/// Voxel edge length of level 1 (far), meters.
pub const CANOPY_LEVEL1_CELL_M: f32 = 16.0;
/// Spherical leaf-angle projection factor `G` (Ross 1981).
pub const CANOPY_LEAF_G: f32 = 0.5;
/// Maximum encoded leaf area density (m^2 of leaf per m^3 of canopy).
pub const CANOPY_RHO_MAX: f32 = 4.0;
/// Frames over which a full derive rebuild is spread (16 Z-slices per frame).
pub const CANOPY_REBUILD_FRAMES: u32 = 8;
/// Quantization step for sun direction rebuild triggers (matches terrain bounce grids).
pub const CANOPY_SUN_KEY_STEP: f32 = 1.0 / 1024.0;
/// Upper clamp on proxy opacity before inverting `L = -2 ln(1 - alpha)`.
pub const CANOPY_MAX_OPACITY: f32 = 0.995;
/// Maximum optical depth integrated along a ray before early exit.
pub const CANOPY_MAX_OPTICAL_DEPTH: f32 = 6.5;

/// Forward shader define enabled on desktop devices whose view layout carries canopy medium bindings.
pub const CANOPY_FORWARD_DEF: &str = "CANOPY_MEDIUM";
/// Group-0 binding of `CanopyMediumUniform` in `lab_forward.wgsl`.
pub const CANOPY_UNIFORM_BINDING: u32 = 41;
/// Group-0 binding of the 3D `T`/`V` clipmap texture in `lab_forward.wgsl`.
pub const CANOPY_TV_BINDING: u32 = 42;
/// Group-0 binding of the 2D-array column `(albedo, T_top)` texture in `lab_forward.wgsl`.
pub const CANOPY_COL_BINDING: u32 = 43;
/// Group-0 binding of the linear repeat sampler in `lab_forward.wgsl`.
pub const CANOPY_SAMP_BINDING: u32 = 44;

/// Minimum sampled textures per fragment stage required to bind the canopy medium in `lab_forward.wgsl`.
const FORWARD_MIN_SAMPLED_TEXTURES: u32 = 48;
/// Minimum uniform buffers per fragment stage required to bind the canopy medium in `lab_forward.wgsl`.
const FORWARD_MIN_UNIFORM_BUFFERS: u32 = 12;
/// Minimum samplers per fragment stage required to bind the canopy medium in `lab_forward.wgsl`.
const FORWARD_MIN_SAMPLERS: u32 = 16;

/// Returns whether a device's forward view layout carries the canopy medium bindings.
/// Mobile OSes and tight-limit devices keep the medium off and omit its bindings.
#[must_use]
pub fn forward_binding_supported(limits: &wgpu::Limits) -> bool {
    !crate::MOBILE_OS
        && limits.max_sampled_textures_per_shader_stage >= FORWARD_MIN_SAMPLED_TEXTURES
        && limits.max_uniform_buffers_per_shader_stage >= FORWARD_MIN_UNIFORM_BUFFERS
        && limits.max_samplers_per_shader_stage >= FORWARD_MIN_SAMPLERS
}

/// Inserts `CANOPY_FORWARD_DEF` into `defs` when `device` supports the canopy medium bindings.
pub(crate) fn add_forward_defs(
    device: &wgpu::Device,
    defs: &mut HashMap<String, naga_oil::compose::ShaderDefValue>,
) {
    if forward_binding_supported(&device.limits()) {
        defs.insert(
            CANOPY_FORWARD_DEF.to_string(),
            naga_oil::compose::ShaderDefValue::Bool(true),
        );
    }
}

/// Runtime settings for the far-field canopy density clipmap.
///
/// Disabled by default until look sign-off; mobile tiers stay off (`levels = 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanopyMediumSettings {
    /// Master switch. When `false`, no GPU pass runs and frames remain bit-identical.
    pub enabled: bool,
    /// Number of active clipmap levels (`0` = off, `1` = 16 m level 1 only, `2` = 4 m + 16 m).
    pub levels: u8,
}

impl Default for CanopyMediumSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            levels: 2,
        }
    }
}

impl CanopyMediumSettings {
    /// Returns the recommended level count for a render profile preset (`2` on Desktop High/Ultra/
    /// Cinematic, `1` on Desktop Low/Deck, `0` on Mobile tiers).
    #[must_use]
    pub const fn default_levels_for_preset(preset: RenderProfilePreset) -> u8 {
        match preset {
            RenderProfilePreset::DesktopHigh
            | RenderProfilePreset::DesktopUltra
            | RenderProfilePreset::Cinematic => 2,
            RenderProfilePreset::DesktopLow | RenderProfilePreset::Deck => 1,
            RenderProfilePreset::MobileLow | RenderProfilePreset::MobileHigh => 0,
        }
    }

    /// Returns default settings for `preset` (disabled by default, carrying the tier's level count).
    #[must_use]
    pub const fn for_preset(preset: RenderProfilePreset) -> Self {
        Self {
            enabled: false,
            levels: Self::default_levels_for_preset(preset),
        }
    }

    /// Effective active level count (`0`, `1`, or `2`). Returns `0` when disabled.
    #[must_use]
    pub const fn active_levels(self) -> u8 {
        if !self.enabled {
            return 0;
        }
        if self.levels >= 2 { 2 } else { self.levels }
    }

    /// Returns sanitized settings with `levels` clamped to `0..=2`.
    #[must_use]
    pub const fn sanitized(self) -> Self {
        let levels = if self.levels > 2 { 2 } else { self.levels };
        Self {
            enabled: self.enabled && levels > 0,
            levels,
        }
    }
}

/// Why the canopy medium last started a full rebuild.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CanopyRebuildReason {
    /// No full rebuild has run yet.
    #[default]
    None,
    /// Initial allocation of the clipmap.
    Init,
    /// Camera moved past the incremental slab limit or triggered a cut.
    CameraCut,
    /// Quantized sun direction stepped to a new bin.
    SunStep,
    /// Resident canopy proxy list changed.
    ProxiesChanged,
    /// Active level count or enable setting changed.
    SettingsChanged,
}

impl CanopyRebuildReason {
    /// Stable lowercase identifier for agent protocol responses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Init => "init",
            Self::CameraCut => "camera_cut",
            Self::SunStep => "sun_step",
            Self::ProxiesChanged => "proxies_changed",
            Self::SettingsChanged => "settings_changed",
        }
    }
}

/// Observable state of the canopy medium reported by `FrameRenderer::canopy_medium_state` and
/// the `render.canopy_medium` agent method.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CanopyMediumState {
    /// Whether the canopy medium is active.
    pub enabled: bool,
    /// Number of active clipmap levels (`0`, `1`, or `2`).
    pub levels: u8,
    /// Allocated GPU texture and buffer memory in bytes (`0` when disabled).
    pub bytes: u64,
    /// Incremental or rebuild slabs filled on the last prepared frame.
    pub slabs_filled_this_frame: u32,
    /// Cause of the most recent full rebuild.
    pub last_rebuild: CanopyRebuildReason,
    /// Renderer frame index when the most recent full rebuild started.
    pub last_rebuild_frame: u64,
    /// Remaining frames in an in-progress spread rebuild (`0` when settled).
    pub rebuild_remaining_frames: u32,
    /// Number of resident canopy proxy instances registered.
    pub proxies: u32,
    /// GPU time of the last `canopy_medium.fill` pass in milliseconds.
    pub fill_ms: f32,
    /// GPU time of the last `canopy_medium.derive` pass in milliseconds.
    pub derive_ms: f32,
}

/// One world-space canopy voxel splatted into the density clipmap (32 bytes, GPU-ready).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct CanopySplatVoxel {
    /// World center XYZ (meters) and half-extent W (meters).
    pub pos_half: [f32; 4],
    /// Linear leaf albedo RGB and total leaf area A (square meters).
    pub albedo_area: [f32; 4],
}

impl CanopySplatVoxel {
    /// Creates a splat voxel from a world center, cube edge length (meters), linear leaf albedo,
    /// and turbid opacity `alpha` (`0..=1`), inverting `alpha = 1 - exp(-0.5 L)` to total leaf
    /// area `L * size^2`.
    #[must_use]
    pub fn from_opacity(center: [f32; 3], size_m: f32, albedo: [f32; 3], opacity: f32) -> Self {
        let leaf_area = opacity_to_leaf_area(opacity, size_m);
        Self {
            pos_half: [center[0], center[1], center[2], (size_m * 0.5).max(0.0)],
            albedo_area: [
                albedo[0].clamp(0.0, 1.0),
                albedo[1].clamp(0.0, 1.0),
                albedo[2].clamp(0.0, 1.0),
                leaf_area,
            ],
        }
    }

    /// Creates a splat voxel directly from a world center, cube edge length (meters), linear
    /// leaf albedo, and leaf area density `rho` (m^2 / m^3).
    #[must_use]
    pub fn from_density(center: [f32; 3], size_m: f32, albedo: [f32; 3], rho: f32) -> Self {
        let size = size_m.max(0.0);
        let leaf_area = rho.max(0.0) * size * size * size;
        Self {
            pos_half: [center[0], center[1], center[2], size * 0.5],
            albedo_area: [
                albedo[0].clamp(0.0, 1.0),
                albedo[1].clamp(0.0, 1.0),
                albedo[2].clamp(0.0, 1.0),
                leaf_area,
            ],
        }
    }
}

/// Inverts turbid-medium voxel opacity `alpha = 1 - exp(-G * L)` (`G = 0.5`, ADR-2445) to
/// total leaf area `L * voxel_size^2` in square meters.
#[must_use]
pub fn opacity_to_leaf_area(opacity: f32, voxel_size_m: f32) -> f32 {
    if !opacity.is_finite() || opacity <= 0.0 || !voxel_size_m.is_finite() || voxel_size_m <= 0.0 {
        return 0.0;
    }
    let a = opacity.clamp(0.0, CANOPY_MAX_OPACITY);
    let leaf_area_ratio = -(1.0 - a).ln() / CANOPY_LEAF_G;
    leaf_area_ratio * voxel_size_m * voxel_size_m
}

/// One resident canopy proxy registered with the clipmap (an HLOD scatter voxel proxy, a
/// per-asset voxel far proxy, or a synthetic test canopy).
#[derive(Clone, Debug)]
pub struct CanopyProxyInstance {
    /// World-space AABB minimum corner (meters).
    pub aabb_min: [f32; 3],
    /// World-space AABB maximum corner (meters).
    pub aabb_max: [f32; 3],
    /// Splat voxels sized for level 0 (4 m cells).
    pub fine: Arc<[CanopySplatVoxel]>,
    /// Splat voxels sized for level 1 (16 m cells).
    pub coarse: Arc<[CanopySplatVoxel]>,
}

impl CanopyProxyInstance {
    /// Extracts fine (`<= 4 m`) and coarse (`<= 16 m`) splat voxel lists from a cooked
    /// `VoxelFarProxy` placed at column-major transform `model`.
    #[must_use]
    pub fn from_voxel_far_proxy(proxy: &VoxelFarProxy, model: [[f32; 4]; 4]) -> Self {
        let sx = (model[0][0] * model[0][0] + model[0][1] * model[0][1] + model[0][2] * model[0][2]).sqrt();
        let sy = (model[1][0] * model[1][0] + model[1][1] * model[1][1] + model[1][2] * model[1][2]).sqrt();
        let sz = (model[2][0] * model[2][0] + model[2][1] * model[2][1] + model[2][2] * model[2][2]).sqrt();
        let max_scale = sx.max(sy).max(sz).max(1e-6);

        let fine_level = pick_proxy_level(proxy, max_scale, CANOPY_LEVEL0_CELL_M);
        let coarse_level = pick_proxy_level(proxy, max_scale, CANOPY_LEVEL1_CELL_M);

        let fine_vec = extract_level_splats(proxy, fine_level, model, max_scale);
        let coarse_vec = if coarse_level == fine_level {
            fine_vec.clone()
        } else {
            extract_level_splats(proxy, coarse_level, model, max_scale)
        };
        let (aabb_min, aabb_max) = splats_aabb(&fine_vec);
        Self {
            aabb_min,
            aabb_max,
            fine: Arc::from(fine_vec),
            coarse: Arc::from(coarse_vec),
        }
    }

    /// Creates a proxy instance from explicit world-space splat voxels (reused for both levels).
    #[must_use]
    pub fn from_splats(splats: Vec<CanopySplatVoxel>) -> Self {
        let (aabb_min, aabb_max) = splats_aabb(&splats);
        let shared: Arc<[CanopySplatVoxel]> = Arc::from(splats);
        Self {
            aabb_min,
            aabb_max,
            fine: Arc::clone(&shared),
            coarse: shared,
        }
    }

    /// Returns whether this proxy's world AABB overlaps `[min, max]`.
    #[must_use]
    pub fn overlaps_aabb(&self, min: [f32; 3], max: [f32; 3]) -> bool {
        self.aabb_max[0] > min[0]
            && self.aabb_min[0] < max[0]
            && self.aabb_max[1] > min[1]
            && self.aabb_min[1] < max[1]
            && self.aabb_max[2] > min[2]
            && self.aabb_min[2] < max[2]
    }

    /// Returns the splat slice suited to a clipmap cell edge `cell_m`.
    #[must_use]
    pub fn splats_for_cell(&self, cell_m: f32) -> &[CanopySplatVoxel] {
        if cell_m >= CANOPY_LEVEL1_CELL_M * 0.75 {
            &self.coarse
        } else {
            &self.fine
        }
    }
}

fn pick_proxy_level(proxy: &VoxelFarProxy, scale: f32, target_cell_m: f32) -> usize {
    if proxy.levels.is_empty() {
        return 0;
    }
    let mut best = 0usize;
    for (i, lvl) in proxy.levels.iter().enumerate() {
        if lvl.voxel_size * scale <= target_cell_m * 1.01 {
            best = i;
        }
    }
    best
}

fn transform_point(m: [[f32; 4]; 4], p: [f32; 3]) -> [f32; 3] {
    [
        m[0][0] * p[0] + m[1][0] * p[1] + m[2][0] * p[2] + m[3][0],
        m[0][1] * p[0] + m[1][1] * p[1] + m[2][1] * p[2] + m[3][1],
        m[0][2] * p[0] + m[1][2] * p[1] + m[2][2] * p[2] + m[3][2],
    ]
}

fn extract_level_splats(
    proxy: &VoxelFarProxy,
    level_idx: usize,
    model: [[f32; 4]; 4],
    scale: f32,
) -> Vec<CanopySplatVoxel> {
    let Some(level) = proxy.levels.get(level_idx) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let brick_start = level.brick_offset as usize;
    let brick_end = brick_start
        .saturating_add(level.brick_count as usize)
        .min(proxy.bricks.len());
    let world_voxel = level.voxel_size * scale;
    for brick in &proxy.bricks[brick_start..brick_end] {
        let bxyz = brick.brick_xyz();
        let mut mask = brick.mask();
        let mut v_off = brick.voxel_offset as usize;
        while mask != 0 {
            let bit = mask.trailing_zeros();
            mask &= mask - 1;
            let Some(sample) = proxy.voxels.get(v_off) else {
                break;
            };
            v_off += 1;
            let opacity = sample.opacity();
            if opacity <= 0.0 {
                continue;
            }
            let lx = bxyz[0] * 4 + (bit & 3);
            let ly = bxyz[1] * 4 + ((bit >> 2) & 3);
            let lz = bxyz[2] * 4 + ((bit >> 4) & 3);
            let local_c = [
                proxy.origin[0] + (lx as f32 + 0.5) * level.voxel_size,
                proxy.origin[1] + (ly as f32 + 0.5) * level.voxel_size,
                proxy.origin[2] + (lz as f32 + 0.5) * level.voxel_size,
            ];
            let world_c = transform_point(model, local_c);
            out.push(CanopySplatVoxel::from_opacity(
                world_c,
                world_voxel,
                sample.rgb(),
                opacity,
            ));
        }
    }
    out
}

fn splats_aabb(splats: &[CanopySplatVoxel]) -> ([f32; 3], [f32; 3]) {
    if splats.is_empty() {
        return ([0.0; 3], [0.0; 3]);
    }
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for s in splats {
        let h = s.pos_half[3].max(0.0);
        for k in 0..3 {
            min[k] = min[k].min(s.pos_half[k] - h);
            max[k] = max[k].max(s.pos_half[k] + h);
        }
    }
    (min, max)
}

/// GPU uniform layout shared with `canopy_medium_sample.wgsl` (96 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct CanopyMediumUniform {
    /// `[levels, total_y_slices, fine_slot0_flag, enabled_flag]`.
    pub ctrl: [f32; 4],
    /// Slot 0: `[center_x, center_y, center_z, inv_cell_m]`.
    pub slot0_center_inv: [f32; 4],
    /// Slot 0: `[wrap_origin_x, origin_y, wrap_origin_z, half_xz_m]`.
    pub slot0_wrap_half: [f32; 4],
    /// Slot 1: `[center_x, center_y, center_z, inv_cell_m]`.
    pub slot1_center_inv: [f32; 4],
    /// Slot 1: `[wrap_origin_x, origin_y, wrap_origin_z, half_xz_m]`.
    pub slot1_wrap_half: [f32; 4],
    /// Continuous (unsnapped) camera eye in local space (`xyz`) and validity flag (`w = 1.0`).
    pub origin: [f32; 4],
}

/// Result of sampling the canopy medium at one world position (mirrors WGSL `CanopySample`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanopySample {
    /// Sun transmittance `T` in `[0, 1]`.
    pub sun_t: f32,
    /// Sky visibility `V` in `[0, 1]`.
    pub sky_v: f32,
    /// Canopy-top sun transmittance `T_top` in `[0, 1]`.
    pub top_t: f32,
    /// Coverage weight in `[0, 1]`.
    pub weight: f32,
    /// Column mean linear leaf albedo `rho_leaf`.
    pub albedo: [f32; 3],
}

impl Default for CanopySample {
    fn default() -> Self {
        Self {
            sun_t: 1.0,
            sky_v: 1.0,
            top_t: 1.0,
            weight: 0.0,
            albedo: [0.12, 0.22, 0.06],
        }
    }
}

/// Quantized sun direction key matching `regia_terrain::bounce`'s `1/1024` bin width.
#[must_use]
pub fn canopy_sun_key(to_sun: [f32; 3]) -> [u32; 3] {
    to_sun.map(|c| {
        if !c.is_finite() {
            return c.to_bits();
        }
        let mut q = (c / CANOPY_SUN_KEY_STEP).round() * CANOPY_SUN_KEY_STEP;
        if q == 0.0 {
            q = 0.0;
        }
        q.to_bits()
    })
}

/// Six cosine-weighted upper-hemisphere unit directions (zenith + 5 azimuths at
/// `cos theta = sqrt(5/12)`, `sin theta = sqrt(7/12)`), matching `canopy_medium.wgsl`.
#[must_use]
pub fn sky_cone_directions() -> [[f32; 3]; 6] {
    let sy = (5.0f32 / 12.0).sqrt();
    let sr = (7.0f32 / 12.0).sqrt();
    let mut dirs = [[0.0f32; 3]; 6];
    dirs[0] = [0.0, 1.0, 0.0];
    for k in 0..5 {
        let ang = k as f32 * (std::f32::consts::TAU / 5.0);
        dirs[k + 1] = [sr * ang.cos(), sy, sr * ang.sin()];
    }
    dirs
}

/// Closed-form sky visibility `V` for a uniform horizontal canopy slab of leaf area index `lai`
/// over the six cosine-weighted upward cones.
#[must_use]
pub fn analytic_slab_sky_visibility(lai: f32) -> f32 {
    let dirs = sky_cone_directions();
    let sum: f32 = dirs.iter().map(|d| (-CANOPY_LEAF_G * lai / d[1]).exp()).sum();
    sum / 6.0
}

/// Closed-form Beer–Lambert sun transmittance `T` through a uniform canopy slab of leaf area
/// index `lai` under a sun at elevation `elevation_rad`.
#[must_use]
pub fn analytic_slab_sun_transmittance(lai: f32, elevation_rad: f32) -> f32 {
    (-CANOPY_LEAF_G * lai / elevation_rad.sin().max(1e-4)).exp()
}

/// Applies sky visibility `V` and one-bounce canopy-tinted light to analytic sky radiance
/// `sky_rad` (`E_sky / pi`), mirroring `canopy_medium_indirect` in `canopy_medium_sample.wgsl`.
#[must_use]
pub fn canopy_medium_indirect(
    sky_rad: [f32; 3],
    sun_rad: [f32; 3],
    sun_sin_el: f32,
    s: CanopySample,
) -> [f32; 3] {
    if s.weight <= 0.0 || s.sky_v >= 0.999 {
        return sky_rad;
    }
    let inv_pi = std::f32::consts::FRAC_1_PI;
    let sun_term = sun_sin_el.max(0.0) * s.top_t * inv_pi;
    std::array::from_fn(|k| {
        let bounce = s.albedo[k] * (sun_rad[k] * sun_term + sky_rad[k]);
        bounce + (sky_rad[k] - bounce) * s.sky_v
    })
}

/// Computes the combined direct-sun visibility across the last CSM cascade's fade band
/// (convex blend `mix(csm_vis, canopy_t, edge)`, ADR-16450).
#[must_use]
pub fn cascade_end_sun_visibility(
    view_z: f32,
    prev_split: f32,
    last_split: f32,
    csm_vis: f32,
    canopy_t: f32,
) -> f32 {
    let band = ((last_split - prev_split) * 0.15).max(1e-3);
    let edge = ((view_z - (last_split - band)) / band).clamp(0.0, 1.0);
    csm_vis + (canopy_t - csm_vis) * edge
}

/// Wraps a world grid coordinate into `[0, 128)`.
#[inline]
pub(crate) fn wrap_xz(g: i32) -> u32 {
    g.rem_euclid(CANOPY_CLIPMAP_XZ as i32) as u32
}

/// Maps a toroidal texture coordinate `t` in `[0, 128)` to the unique world grid coordinate
/// inside `[origin_g, origin_g + 128)`.
#[inline]
pub(crate) fn texel_to_world_xz(t: i32, origin_g: i32) -> i32 {
    let origin_t = origin_g.rem_euclid(CANOPY_CLIPMAP_XZ as i32);
    let delta = (t - origin_t).rem_euclid(CANOPY_CLIPMAP_XZ as i32);
    origin_g + delta
}

/// Computes the wrap-aligned world origin (`floor(center / span) * span`) so toroidal UVs
/// remain exact and small even far from the world origin.
#[inline]
pub(crate) fn wrap_origin_m(center_m: f32, cell_m: f32) -> f32 {
    let span = CANOPY_CLIPMAP_XZ as f32 * cell_m;
    (center_m / span).floor() * span
}

/// One dirty world-space box to fill into `density` and one texture-space box to derive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirtySlab {
    /// World-grid minimum corner `[gx, gy, gz]` for fill.
    pub(crate) fill_min: [i32; 3],
    /// Texture-space minimum corner `[tx, 0, tz]` for derive and column passes.
    pub(crate) tex_min: [i32; 3],
    /// Dimensions `[bw, bh, bd]` (bh = 32).
    pub(crate) dims: [u32; 3],
}

/// Per-level clipmap tracking state shared between CPU mirror and GPU driver.
#[derive(Clone, Debug)]
pub(crate) struct LevelTrack {
    pub(crate) cell_m: f32,
    pub(crate) origin_g: [i32; 3],
    pub(crate) initialized: bool,
    /// Frames to wait before starting a staggered full fill (`0` for slot 0, `3` for slot 1).
    pub(crate) fill_delay: u32,
    /// Remaining fill chunks in an in-progress spread full rebuild.
    pub(crate) fill_chunks_remaining: u32,
    /// Next world-grid Z offset (`0..128`) for spread fill.
    pub(crate) next_fill_z: u32,
    /// Remaining derive chunks in an in-progress spread rebuild.
    pub(crate) derive_chunks_remaining: u32,
    /// Next world-grid Z offset (`0..128`) for spread derive.
    pub(crate) next_derive_z: u32,
}

impl LevelTrack {
    pub(crate) fn new(cell_m: f32) -> Self {
        Self {
            cell_m,
            origin_g: [0; 3],
            initialized: false,
            fill_delay: 0,
            fill_chunks_remaining: 0,
            next_fill_z: 0,
            derive_chunks_remaining: 0,
            next_derive_z: 0,
        }
    }

    /// Remaining frames until this level's spread rebuild finishes.
    pub(crate) fn rebuild_remaining(&self) -> u32 {
        self.fill_delay + self.fill_chunks_remaining + self.derive_chunks_remaining
    }

    pub(crate) fn snapped_origin_for_eye(&self, eye: [f32; 3]) -> [i32; 3] {
        let half_xz = (CANOPY_CLIPMAP_XZ / 2) as i32;
        // Bias vertical window downward (20 slices below eye, 12 slices above) so elevated
        // cameras looking across rolling forests keep both ground and canopy inside the volume.
        let origin_y_below = 20i32;
        let cx = (eye[0] / self.cell_m).round() as i32;
        let cy = (eye[1] / self.cell_m).round() as i32;
        let cz = (eye[2] / self.cell_m).round() as i32;
        // Apply 4-voxel vertical hysteresis once initialized so small terrain undulation
        // does not trigger full Y rebuilds while sliding horizontally.
        let origin_y = if self.initialized {
            let cur_cy = self.origin_g[1] + origin_y_below;
            if (cy - cur_cy).abs() < 4 {
                self.origin_g[1]
            } else {
                cy - origin_y_below
            }
        } else {
            cy - origin_y_below
        };
        [cx - half_xz, origin_y, cz - half_xz]
    }

    pub(crate) fn world_center(&self) -> [f32; 3] {
        let half_xz = (CANOPY_CLIPMAP_XZ / 2) as f32;
        let half_y = (CANOPY_CLIPMAP_Y / 2) as f32;
        [
            (self.origin_g[0] as f32 + half_xz) * self.cell_m,
            (self.origin_g[1] as f32 + half_y) * self.cell_m,
            (self.origin_g[2] as f32 + half_xz) * self.cell_m,
        ]
    }

    pub(crate) fn uniform_vectors(&self) -> ([f32; 4], [f32; 4]) {
        let center = self.world_center();
        let inv_cell = 1.0 / self.cell_m;
        let half_xz = (CANOPY_CLIPMAP_XZ / 2) as f32 * self.cell_m;
        let origin_y = self.origin_g[1] as f32 * self.cell_m;
        (
            [center[0], center[1], center[2], inv_cell],
            [
                wrap_origin_m(center[0], self.cell_m),
                origin_y,
                wrap_origin_m(center[2], self.cell_m),
                half_xz,
            ],
        )
    }

    /// Plans fill and derive slabs for this frame given `eye`, `force_full_fill`,
    /// `force_sun_rebuild`, and `(slot_idx, active_levels)`.
    /// Returns `(fill_slabs, derive_slabs, started_rebuild)`.
    pub(crate) fn plan_step(
        &mut self,
        eye: [f32; 3],
        force_full_fill: bool,
        force_sun_rebuild: bool,
        slot_idx: usize,
        active_levels: u8,
    ) -> (Vec<DirtySlab>, Vec<DirtySlab>, Option<CanopyRebuildReason>) {
        let new_origin = self.snapped_origin_for_eye(eye);
        let dx = new_origin[0] - self.origin_g[0];
        let dy = new_origin[1] - self.origin_g[1];
        let dz = new_origin[2] - self.origin_g[2];
        let is_cut = !self.initialized || dy != 0 || dx.abs() > 8 || dz.abs() > 8;

        let mut fill_slabs = Vec::new();
        let mut derive_slabs = Vec::new();
        let mut started = None;

        if is_cut || force_full_fill {
            let reason = if !self.initialized {
                CanopyRebuildReason::Init
            } else if force_full_fill && !is_cut {
                CanopyRebuildReason::ProxiesChanged
            } else {
                CanopyRebuildReason::CameraCut
            };
            self.origin_g = new_origin;
            self.initialized = true;
            // Stagger full rebuilds across CANOPY_REBUILD_FRAMES = 8 frames so at most one
            // level fills or derives on any frame and derive never reads an unfilled density slice:
            // - 1 level: fill 4 frames (32 Z-slices/frame), derive 4 frames (32 Z-slices/frame).
            // - 2 levels: level 1 fills frame 0 (128 slices) and derives frames 1..5 (32x4);
            //   level 0 waits frame 0, fills frames 1..5 (32x4), derives frames 5..8 ([42,43,43]).
            if active_levels >= 2 {
                if slot_idx == 0 {
                    self.fill_delay = 1;
                    self.fill_chunks_remaining = 4;
                    self.derive_chunks_remaining = 3;
                } else {
                    self.fill_delay = 0;
                    self.fill_chunks_remaining = 1;
                    self.derive_chunks_remaining = 4;
                }
            } else {
                self.fill_delay = 0;
                self.fill_chunks_remaining = 4;
                self.derive_chunks_remaining = 4;
            }
            self.next_fill_z = 0;
            self.next_derive_z = 0;
            started = Some(reason);
        } else {
            // Incremental toroidal slide along X and Z (one slab per texel of travel).
            let old_origin = self.origin_g;
            self.origin_g = new_origin;
            if dx > 0 {
                for step in 0..dx {
                    let gx = old_origin[0] + CANOPY_CLIPMAP_XZ as i32 + step;
                    let tx = wrap_xz(gx) as i32;
                    let slab = DirtySlab {
                        fill_min: [gx, self.origin_g[1], self.origin_g[2]],
                        tex_min: [tx, 0, 0],
                        dims: [1, CANOPY_CLIPMAP_Y, CANOPY_CLIPMAP_XZ],
                    };
                    fill_slabs.push(slab);
                    derive_slabs.push(slab);
                }
            } else if dx < 0 {
                for step in 0..(-dx) {
                    let gx = new_origin[0] + step;
                    let tx = wrap_xz(gx) as i32;
                    let slab = DirtySlab {
                        fill_min: [gx, self.origin_g[1], self.origin_g[2]],
                        tex_min: [tx, 0, 0],
                        dims: [1, CANOPY_CLIPMAP_Y, CANOPY_CLIPMAP_XZ],
                    };
                    fill_slabs.push(slab);
                    derive_slabs.push(slab);
                }
            }
            if dz > 0 {
                for step in 0..dz {
                    let gz = old_origin[2] + CANOPY_CLIPMAP_XZ as i32 + step;
                    let tz = wrap_xz(gz) as i32;
                    let slab = DirtySlab {
                        fill_min: [self.origin_g[0], self.origin_g[1], gz],
                        tex_min: [0, 0, tz],
                        dims: [CANOPY_CLIPMAP_XZ, CANOPY_CLIPMAP_Y, 1],
                    };
                    fill_slabs.push(slab);
                    derive_slabs.push(slab);
                }
            } else if dz < 0 {
                for step in 0..(-dz) {
                    let gz = new_origin[2] + step;
                    let tz = wrap_xz(gz) as i32;
                    let slab = DirtySlab {
                        fill_min: [self.origin_g[0], self.origin_g[1], gz],
                        tex_min: [0, 0, tz],
                        dims: [CANOPY_CLIPMAP_XZ, CANOPY_CLIPMAP_Y, 1],
                    };
                    fill_slabs.push(slab);
                    derive_slabs.push(slab);
                }
            }
            if force_sun_rebuild {
                self.fill_delay = 0;
                self.fill_chunks_remaining = 0;
                self.next_fill_z = 0;
                self.derive_chunks_remaining = CANOPY_REBUILD_FRAMES;
                self.next_derive_z = 0;
                started = Some(CanopyRebuildReason::SunStep);
            }
        }

        // Advance one phase step of any active staggered rebuild: delay -> fill -> derive.
        if self.fill_delay > 0 {
            self.fill_delay -= 1;
        } else if self.fill_chunks_remaining > 0 {
            let rem_z = CANOPY_CLIPMAP_XZ - self.next_fill_z;
            let slices = if self.fill_chunks_remaining == 1 {
                rem_z
            } else {
                rem_z.div_ceil(self.fill_chunks_remaining).div_ceil(4) * 4
            };
            let gz0 = self.origin_g[2] + self.next_fill_z as i32;
            fill_slabs.push(DirtySlab {
                fill_min: [self.origin_g[0], self.origin_g[1], gz0],
                tex_min: [0, 0, wrap_xz(gz0) as i32],
                dims: [CANOPY_CLIPMAP_XZ, CANOPY_CLIPMAP_Y, slices],
            });
            self.next_fill_z += slices;
            self.fill_chunks_remaining -= 1;
        } else if self.derive_chunks_remaining > 0 {
            let rem_z = CANOPY_CLIPMAP_XZ - self.next_derive_z;
            let slices = if self.derive_chunks_remaining == 1 {
                rem_z
            } else {
                rem_z / self.derive_chunks_remaining
            };
            let gz0 = self.origin_g[2] + self.next_derive_z as i32;
            let tz0 = wrap_xz(gz0);
            let first = (CANOPY_CLIPMAP_XZ - tz0).min(slices);
            derive_slabs.push(DirtySlab {
                fill_min: [self.origin_g[0], self.origin_g[1], gz0],
                tex_min: [0, 0, tz0 as i32],
                dims: [CANOPY_CLIPMAP_XZ, CANOPY_CLIPMAP_Y, first],
            });
            if first < slices {
                derive_slabs.push(DirtySlab {
                    fill_min: [self.origin_g[0], self.origin_g[1], gz0 + first as i32],
                    tex_min: [0, 0, 0],
                    dims: [CANOPY_CLIPMAP_XZ, CANOPY_CLIPMAP_Y, slices - first],
                });
            }
            self.next_derive_z += slices;
            self.derive_chunks_remaining -= 1;
        }

        (fill_slabs, derive_slabs, started)
    }
}

/// CPU mirror of one clipmap level (`128 x 32 x 128`), bit-aligned with the GPU `Rgba8Unorm`
/// density texture, `Rg8Unorm` derived `T`/`V` texture, and `Rgba8Unorm` column map.
#[derive(Clone, Debug)]
pub struct CanopyLevelCpu {
    track: LevelTrack,
    /// `Rgba8Unorm` density texture indexed by `((tz * 32 + ty) * 128 + tx)`.
    density: Vec<[u8; 4]>,
    /// `Rg8Unorm` derived `[T, V]` texture indexed by `((tz * 32 + ty) * 128 + tx)`.
    derived: Vec<[u8; 2]>,
    /// `Rgba8Unorm` column `[albedo.rgb, T_top]` indexed by `(tz * 128 + tx)`.
    column: Vec<[u8; 4]>,
}

impl CanopyLevelCpu {
    /// Creates an empty level with voxel spacing `cell_m`.
    #[must_use]
    pub fn new(cell_m: f32) -> Self {
        let count = (CANOPY_CLIPMAP_XZ * CANOPY_CLIPMAP_Y * CANOPY_CLIPMAP_XZ) as usize;
        let cols = (CANOPY_CLIPMAP_XZ * CANOPY_CLIPMAP_XZ) as usize;
        Self {
            track: LevelTrack::new(cell_m),
            density: vec![[0, 0, 0, 0]; count],
            derived: vec![[255, 255]; count],
            column: vec![[31, 56, 15, 255]; cols],
        }
    }

    /// Voxel spacing in meters.
    #[must_use]
    pub fn cell_m(&self) -> f32 {
        self.track.cell_m
    }

    /// World-grid minimum corner `[gx, gy, gz]`.
    #[must_use]
    pub fn origin_g(&self) -> [i32; 3] {
        self.track.origin_g
    }

    /// Remaining chunks in an in-progress spread rebuild.
    #[must_use]
    pub fn rebuild_remaining(&self) -> u32 {
        self.track.rebuild_remaining()
    }

    /// Raw `Rg8Unorm` derived `[T, V]` slice (length `128 * 32 * 128`).
    #[must_use]
    pub fn derived_bytes(&self) -> &[[u8; 2]] {
        &self.derived
    }

    #[inline]
    fn idx3(tx: u32, ty: u32, tz: u32) -> usize {
        ((tz * CANOPY_CLIPMAP_Y + ty) * CANOPY_CLIPMAP_XZ + tx) as usize
    }

    #[inline]
    fn idx2(tx: u32, tz: u32) -> usize {
        (tz * CANOPY_CLIPMAP_XZ + tx) as usize
    }

    fn load_rho(&self, g: [i32; 3]) -> f32 {
        let tx = wrap_xz(g[0]);
        let ty = (g[1] - self.track.origin_g[1]) as u32;
        let tz = wrap_xz(g[2]);
        let enc = f32::from(self.density[Self::idx3(tx, ty, tz)][3]) / 255.0;
        enc * enc * CANOPY_RHO_MAX
    }

    fn fill_slab(&mut self, slab: DirtySlab, proxies: &[CanopyProxyInstance]) {
        let cell = self.track.cell_m;
        let inv_cell = 1.0 / cell;
        let bw = slab.dims[0] as usize;
        let bh = slab.dims[1] as usize;
        let bd = slab.dims[2] as usize;
        let mut accum = vec![[0u32; 4]; bw * bh * bd];
        let b_min = slab.fill_min;
        let b_max = [
            b_min[0] + slab.dims[0] as i32,
            b_min[1] + slab.dims[1] as i32,
            b_min[2] + slab.dims[2] as i32,
        ];
        let pad_xz = if cell >= 12.0 { 0.75 * cell } else { 0.0 };
        let w_min = [
            b_min[0] as f32 * cell - pad_xz,
            b_min[1] as f32 * cell,
            b_min[2] as f32 * cell - pad_xz,
        ];
        let w_max = [
            b_max[0] as f32 * cell + pad_xz,
            b_max[1] as f32 * cell,
            b_max[2] as f32 * cell + pad_xz,
        ];
        const AREA_SCALE: f32 = 1024.0;

        for proxy in proxies {
            if !proxy.overlaps_aabb(w_min, w_max) {
                continue;
            }
            for sv in proxy.splats_for_cell(cell) {
                let half = sv.pos_half[3];
                let area = sv.albedo_area[3];
                if half <= 0.0 || area <= 0.0 {
                    continue;
                }
                let half_xz = half + pad_xz;
                let p_min = [
                    sv.pos_half[0] - half_xz,
                    sv.pos_half[1] - half,
                    sv.pos_half[2] - half_xz,
                ];
                let p_max = [
                    sv.pos_half[0] + half_xz,
                    sv.pos_half[1] + half,
                    sv.pos_half[2] + half_xz,
                ];
                let g_min: [i32; 3] =
                    std::array::from_fn(|k| ((p_min[k] * inv_cell).floor() as i32).max(b_min[k]));
                let g_max: [i32; 3] = std::array::from_fn(|k| {
                    (((p_max[k] - 1e-5) * inv_cell).floor() as i32).min(b_max[k] - 1)
                });
                if g_min[0] > g_max[0] || g_min[1] > g_max[1] || g_min[2] > g_max[2] {
                    continue;
                }
                let s_vol = ((2.0 * half_xz) * (2.0 * half) * (2.0 * half_xz)).max(1e-9);
                let rgb = [
                    sv.albedo_area[0].clamp(0.0, 1.0),
                    sv.albedo_area[1].clamp(0.0, 1.0),
                    sv.albedo_area[2].clamp(0.0, 1.0),
                ];
                for gz in g_min[2]..=g_max[2] {
                    let oz = (p_max[2].min((gz + 1) as f32 * cell) - p_min[2].max(gz as f32 * cell)).max(0.0);
                    if oz <= 0.0 {
                        continue;
                    }
                    let lz = (gz - b_min[2]) as usize;
                    for gy in g_min[1]..=g_max[1] {
                        let oy =
                            (p_max[1].min((gy + 1) as f32 * cell) - p_min[1].max(gy as f32 * cell)).max(0.0);
                        if oy <= 0.0 {
                            continue;
                        }
                        let ly = (gy - b_min[1]) as usize;
                        for gx in g_min[0]..=g_max[0] {
                            let ox = (p_max[0].min((gx + 1) as f32 * cell) - p_min[0].max(gx as f32 * cell))
                                .max(0.0);
                            if ox <= 0.0 {
                                continue;
                            }
                            let contrib = area * (ox * oy * oz) / s_vol;
                            let q_area = (contrib * AREA_SCALE).round() as u32;
                            if q_area == 0 {
                                continue;
                            }
                            let lx = (gx - b_min[0]) as usize;
                            let cell_acc = &mut accum[(lz * bh + ly) * bw + lx];
                            cell_acc[0] =
                                cell_acc[0].saturating_add((contrib * rgb[0] * AREA_SCALE).round() as u32);
                            cell_acc[1] =
                                cell_acc[1].saturating_add((contrib * rgb[1] * AREA_SCALE).round() as u32);
                            cell_acc[2] =
                                cell_acc[2].saturating_add((contrib * rgb[2] * AREA_SCALE).round() as u32);
                            cell_acc[3] = cell_acc[3].saturating_add(q_area);
                        }
                    }
                }
            }
        }

        let vol = cell * cell * cell;
        for lz in 0..bd {
            let gz = b_min[2] + lz as i32;
            let tz = wrap_xz(gz);
            for ly in 0..bh {
                let gy = b_min[1] + ly as i32;
                let ty_i = gy - self.track.origin_g[1];
                if !(0..CANOPY_CLIPMAP_Y as i32).contains(&ty_i) {
                    continue;
                }
                let ty = ty_i as u32;
                for lx in 0..bw {
                    let gx = b_min[0] + lx as i32;
                    let tx = wrap_xz(gx);
                    let acc = accum[(lz * bh + ly) * bw + lx];
                    let out = if acc[3] > 0 {
                        let rho = (acc[3] as f32 / AREA_SCALE) / vol;
                        let enc_rho = (rho / CANOPY_RHO_MAX).clamp(0.0, 1.0).sqrt();
                        let inv_a = 1.0 / acc[3] as f32;
                        [
                            ((acc[0] as f32 * inv_a).clamp(0.0, 1.0) * 255.0).round() as u8,
                            ((acc[1] as f32 * inv_a).clamp(0.0, 1.0) * 255.0).round() as u8,
                            ((acc[2] as f32 * inv_a).clamp(0.0, 1.0) * 255.0).round() as u8,
                            (enc_rho * 255.0).round() as u8,
                        ]
                    } else {
                        [0, 0, 0, 0]
                    };
                    self.density[Self::idx3(tx, ty, tz)] = out;
                }
            }
        }
    }

    fn trace_optical_depth(&self, start_g: [i32; 3], dir: [f32; 3], max_steps: i32) -> f32 {
        let mut g = start_g;
        let orig = self.track.origin_g;
        let hi = [
            orig[0] + CANOPY_CLIPMAP_XZ as i32,
            orig[1] + CANOPY_CLIPMAP_Y as i32,
            orig[2] + CANOPY_CLIPMAP_XZ as i32,
        ];
        let step = [
            if dir[0] >= 0.0 { 1 } else { -1 },
            if dir[1] >= 0.0 { 1 } else { -1 },
            if dir[2] >= 0.0 { 1 } else { -1 },
        ];
        let inv = [
            if dir[0].abs() > 1e-6 {
                (1.0 / dir[0]).abs()
            } else {
                1e30
            },
            if dir[1].abs() > 1e-6 {
                (1.0 / dir[1]).abs()
            } else {
                1e30
            },
            if dir[2].abs() > 1e-6 {
                (1.0 / dir[2]).abs()
            } else {
                1e30
            },
        ];
        let mut t_max = [0.5 * inv[0], 0.5 * inv[1], 0.5 * inv[2]];
        let mut t = 0.0f32;
        let mut optical = 0.0f32;
        let cell = self.track.cell_m;
        for _ in 0..max_steps {
            if g[1] < orig[1] || g[1] >= hi[1] {
                break;
            }
            let next_t = t_max[0].min(t_max[1].min(t_max[2]));
            let dt_m = (next_t - t) * cell;
            let sample_g = [
                g[0].clamp(orig[0], hi[0] - 1),
                g[1],
                g[2].clamp(orig[2], hi[2] - 1),
            ];
            let rho = self.load_rho(sample_g);
            if rho > 0.0 {
                optical += CANOPY_LEAF_G * rho * dt_m;
                if optical >= CANOPY_MAX_OPTICAL_DEPTH {
                    return CANOPY_MAX_OPTICAL_DEPTH;
                }
            }
            t = next_t;
            if t_max[0] <= t_max[1] && t_max[0] <= t_max[2] {
                g[0] += step[0];
                t_max[0] += inv[0];
            } else if t_max[1] <= t_max[2] {
                g[1] += step[1];
                t_max[1] += inv[1];
            } else {
                g[2] += step[2];
                t_max[2] += inv[2];
            }
        }
        optical
    }

    fn derive_slab(&mut self, slab: DirtySlab, to_sun: [f32; 3]) {
        let orig = self.track.origin_g;
        let cone_dirs = sky_cone_directions();
        let sun_clamped = if to_sun[1] > 0.005 {
            let v = [to_sun[0], to_sun[1].max(0.02), to_sun[2]];
            let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt().max(1e-6);
            Some([v[0] / len, v[1] / len, v[2] / len])
        } else {
            None
        };
        for lz in 0..slab.dims[2] {
            let tz = slab.tex_min[2] as u32 + lz;
            let gz = texel_to_world_xz(tz as i32, orig[2]);
            for ly in 0..slab.dims[1] {
                let gy = orig[1] + ly as i32;
                for lx in 0..slab.dims[0] {
                    let tx = slab.tex_min[0] as u32 + lx;
                    let gx = texel_to_world_xz(tx as i32, orig[0]);
                    let sun_t = match sun_clamped {
                        Some(d) => (-self.trace_optical_depth([gx, gy, gz], d, 64)).exp(),
                        None => 0.0,
                    };
                    let mut sky_sum = 0.0f32;
                    for d in cone_dirs {
                        sky_sum += (-self.trace_optical_depth([gx, gy, gz], d, 40)).exp();
                    }
                    let sky_v = sky_sum / 6.0;
                    self.derived[Self::idx3(tx, ly, tz)] = [
                        (sun_t.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (sky_v.clamp(0.0, 1.0) * 255.0).round() as u8,
                    ];
                }
            }
        }
        // Update column albedo and canopy-top sun transmittance for the derived XZ footprint.
        for lz in 0..slab.dims[2] {
            let tz = slab.tex_min[2] as u32 + lz;
            for lx in 0..slab.dims[0] {
                let tx = slab.tex_min[0] as u32 + lx;
                let mut sum_a = [0.0f32; 3];
                let mut sum_rho = 0.0f32;
                let mut top_ly: Option<u32> = None;
                for ly in 0..CANOPY_CLIPMAP_Y {
                    let d = self.density[Self::idx3(tx, ly, tz)];
                    let enc = f32::from(d[3]) / 255.0;
                    let rho = enc * enc * CANOPY_RHO_MAX;
                    if rho > 1e-4 {
                        for k in 0..3 {
                            sum_a[k] += (f32::from(d[k]) / 255.0) * rho;
                        }
                        sum_rho += rho;
                        top_ly = Some(ly);
                    }
                }
                let mut mean_a = [0.12f32, 0.22, 0.06];
                let mut top_t = 1.0f32;
                if sum_rho > 1e-5 {
                    for k in 0..3 {
                        mean_a[k] = (sum_a[k] / sum_rho).clamp(0.0, 1.0);
                    }
                    let top_y = (top_ly.unwrap_or(0) + 1).min(CANOPY_CLIPMAP_Y - 1);
                    top_t = f32::from(self.derived[Self::idx3(tx, top_y, tz)][0]) / 255.0;
                } else {
                    let mut n_a = [0.0f32; 3];
                    let mut n_rho = 0.0f32;
                    for (ox, oz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                        let ntx = wrap_xz(tx as i32 + ox);
                        let ntz = wrap_xz(tz as i32 + oz);
                        for ly in 0..CANOPY_CLIPMAP_Y {
                            let d = self.density[Self::idx3(ntx, ly, ntz)];
                            let enc = f32::from(d[3]) / 255.0;
                            let rho = enc * enc * CANOPY_RHO_MAX;
                            if rho > 1e-4 {
                                for k in 0..3 {
                                    n_a[k] += (f32::from(d[k]) / 255.0) * rho;
                                }
                                n_rho += rho;
                            }
                        }
                    }
                    if n_rho > 1e-5 {
                        for k in 0..3 {
                            mean_a[k] = (n_a[k] / n_rho).clamp(0.0, 1.0);
                        }
                    }
                }
                self.column[Self::idx2(tx, tz)] = [
                    (mean_a[0] * 255.0).round() as u8,
                    (mean_a[1] * 255.0).round() as u8,
                    (mean_a[2] * 255.0).round() as u8,
                    (top_t.clamp(0.0, 1.0) * 255.0).round() as u8,
                ];
            }
        }
    }

    /// Reads the quantized `(T, V)` directly at a world voxel grid coordinate `[gx, gy, gz]`.
    #[must_use]
    pub fn texel_tv_at_grid(&self, g: [i32; 3]) -> Option<(f32, f32)> {
        let orig = self.track.origin_g;
        if g[0] < orig[0]
            || g[0] >= orig[0] + CANOPY_CLIPMAP_XZ as i32
            || g[1] < orig[1]
            || g[1] >= orig[1] + CANOPY_CLIPMAP_Y as i32
            || g[2] < orig[2]
            || g[2] >= orig[2] + CANOPY_CLIPMAP_XZ as i32
        {
            return None;
        }
        let tx = wrap_xz(g[0]);
        let ty = (g[1] - orig[1]) as u32;
        let tz = wrap_xz(g[2]);
        let [r, g_ch] = self.derived[Self::idx3(tx, ty, tz)];
        Some((f32::from(r) / 255.0, f32::from(g_ch) / 255.0))
    }

    /// Samples `(sun_t, sky_v, top_t, weight, albedo)` at world position `p` using 4-tap
    /// cubic B-spline horizontal filtering and linear vertical interpolation.
    #[must_use]
    pub fn sample(&self, p: [f32; 3], fade_outer: bool) -> CanopySample {
        let center = self.track.world_center();
        self.sample_with_eye(p, [center[0], center[2]], fade_outer)
    }

    fn sample_tv_y(&self, tx: u32, tz: u32, iy0: u32, iy1: u32, ty_f: f32) -> [f32; 2] {
        let s0 = self.derived[Self::idx3(tx, iy0, tz)];
        let s1 = self.derived[Self::idx3(tx, iy1, tz)];
        let w0 = 1.0 - ty_f;
        [
            (f32::from(s0[0]) * w0 + f32::from(s1[0]) * ty_f) / 255.0,
            (f32::from(s0[1]) * w0 + f32::from(s1[1]) * ty_f) / 255.0,
        ]
    }

    fn sample_with_eye(&self, p: [f32; 3], eye_xz: [f32; 2], fade_outer: bool) -> CanopySample {
        let cell = self.track.cell_m;
        let inv_cell = 1.0 / cell;
        let center = self.track.world_center();
        let half_xz = (CANOPY_CLIPMAP_XZ / 2) as f32 * cell;
        let d_xz = (p[0] - center[0]).abs().max((p[2] - center[2]).abs());
        let origin_y = self.track.origin_g[1] as f32 * cell;
        let ly = (p[1] - origin_y) * inv_cell;
        let r_eye = (p[0] - eye_xz[0]).hypot(p[2] - eye_xz[1]);
        let r_hi = (half_xz - 4.0 * cell).max(half_xz * 0.75);
        let r_lo = half_xz * 0.60;
        if ly >= 31.0 || d_xz >= half_xz - 2.0 * cell || (fade_outer && r_eye >= r_hi) {
            return CanopySample::default();
        }
        let fx = p[0] * inv_cell - 0.5;
        let fy = ly.clamp(0.5, CANOPY_CLIPMAP_Y as f32 - 0.5) - 0.5;
        let fz = p[2] * inv_cell - 0.5;
        let ix0 = fx.floor() as i32;
        let iy0 = (fy.floor() as i32).clamp(0, CANOPY_CLIPMAP_Y as i32 - 1);
        let iz0 = fz.floor() as i32;
        let tx_f = fx - ix0 as f32;
        let ty_f = (fy - iy0 as f32).clamp(0.0, 1.0);
        let tz_f = fz - iz0 as f32;
        let iy1 = (iy0 + 1).min(CANOPY_CLIPMAP_Y as i32 - 1) as u32;
        let iy0_u = iy0 as u32;

        let mut tv = [0.0f32; 2];
        for dz in 0..=1i32 {
            let wz = if dz == 0 { 1.0 - tz_f } else { tz_f };
            let tz = wrap_xz(iz0 + dz);
            for dx in 0..=1i32 {
                let wx = if dx == 0 { 1.0 - tx_f } else { tx_f };
                let tx = wrap_xz(ix0 + dx);
                let w = wx * wz;
                let s = self.sample_tv_y(tx, tz, iy0_u, iy1, ty_f);
                tv[0] += s[0] * w;
                tv[1] += s[1] * w;
            }
        }
        let fade = if fade_outer {
            let edge_xz = smootherstep(r_lo, r_hi, r_eye);
            let edge_y = smootherstep(27.0, 30.5, ly);
            1.0 - (1.0 - edge_xz) * (1.0 - edge_y)
        } else {
            0.0
        };
        let sun_t = tv[0] + (1.0 - tv[0]) * fade;
        let sky_v = tv[1] + (1.0 - tv[1]) * fade;

        let mut col = [0.12f32, 0.22, 0.06, 1.0];
        if sky_v < 0.999 {
            col = [0.0; 4];
            for dz in 0..=1i32 {
                let wz = if dz == 0 { 1.0 - tz_f } else { tz_f };
                let tz = wrap_xz(iz0 + dz);
                for dx in 0..=1i32 {
                    let wx = if dx == 0 { 1.0 - tx_f } else { tx_f };
                    let tx = wrap_xz(ix0 + dx);
                    let w = wx * wz;
                    let c = self.column[Self::idx2(tx, tz)];
                    for k in 0..4 {
                        col[k] += (f32::from(c[k]) / 255.0) * w;
                    }
                }
            }
        }
        CanopySample {
            sun_t,
            sky_v,
            top_t: col[3],
            weight: 1.0 - fade,
            albedo: [col[0], col[1], col[2]],
        }
    }
}

fn smootherstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0).max(1e-6)).clamp(0.0, 1.0);
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

/// Complete CPU mirror of the two-level canopy medium clipmap.
#[derive(Clone, Debug)]
pub struct CanopyMediumCpu {
    settings: CanopyMediumSettings,
    levels: Vec<CanopyLevelCpu>,
    sun_key: Option<[u32; 3]>,
    proxies: Vec<CanopyProxyInstance>,
    proxies_dirty: bool,
    slabs_filled_last: u32,
    last_rebuild: CanopyRebuildReason,
    last_eye: [f32; 3],
    has_eye: bool,
}

impl CanopyMediumCpu {
    /// Creates a new CPU mirror with `settings`.
    #[must_use]
    pub fn new(settings: CanopyMediumSettings) -> Self {
        let s = settings.sanitized();
        let levels = match s.active_levels() {
            0 => Vec::new(),
            1 => vec![CanopyLevelCpu::new(CANOPY_LEVEL1_CELL_M)],
            _ => vec![
                CanopyLevelCpu::new(CANOPY_LEVEL0_CELL_M),
                CanopyLevelCpu::new(CANOPY_LEVEL1_CELL_M),
            ],
        };
        Self {
            settings: s,
            levels,
            sun_key: None,
            proxies: Vec::new(),
            proxies_dirty: false,
            slabs_filled_last: 0,
            last_rebuild: CanopyRebuildReason::None,
            last_eye: [0.0; 3],
            has_eye: false,
        }
    }

    /// Returns the sanitized settings this CPU mirror was built with.
    #[must_use]
    pub fn settings(&self) -> CanopyMediumSettings {
        self.settings
    }

    /// Replaces the resident proxy list and marks the clipmap for rebuild.
    pub fn set_proxies(&mut self, proxies: Vec<CanopyProxyInstance>) {
        self.proxies = proxies;
        self.proxies_dirty = true;
    }

    /// Advances one frame at camera `eye` and unit sun direction `to_sun`.
    /// Returns the number of fill slabs executed across all active levels.
    pub fn step(&mut self, eye: [f32; 3], to_sun: [f32; 3]) -> u32 {
        self.slabs_filled_last = 0;
        self.last_eye = eye;
        self.has_eye = true;
        if self.levels.is_empty() {
            return 0;
        }
        let sk = canopy_sun_key(to_sun);
        let sun_changed = self.sun_key.is_some_and(|prev| prev != sk);
        self.sun_key = Some(sk);
        let force_fill = self.proxies_dirty;
        self.proxies_dirty = false;
        let proxies = &self.proxies;

        let active_levels = self.levels.len() as u8;
        let mut total_slabs = 0u32;
        for (slot_idx, level) in self.levels.iter_mut().enumerate() {
            let (fill_slabs, derive_slabs, reason) =
                level
                    .track
                    .plan_step(eye, force_fill, sun_changed, slot_idx, active_levels);
            if let Some(r) = reason {
                self.last_rebuild = r;
            }
            total_slabs += fill_slabs.len() as u32;
            for slab in fill_slabs {
                level.fill_slab(slab, proxies);
            }
            for slab in derive_slabs {
                level.derive_slab(slab, to_sun);
            }
        }
        self.slabs_filled_last = total_slabs;
        total_slabs
    }

    /// Runs up to `CANOPY_REBUILD_FRAMES` steps at fixed `eye` and `to_sun` until every
    /// spread rebuild finishes.
    pub fn settle(&mut self, eye: [f32; 3], to_sun: [f32; 3]) {
        for _ in 0..CANOPY_REBUILD_FRAMES {
            self.step(eye, to_sun);
            if self.levels.iter().all(|l| l.rebuild_remaining() == 0) {
                break;
            }
        }
    }

    /// Active CPU levels (empty when off, `[level 1]` for 1-level mode, `[level 0, level 1]`
    /// for 2-level mode).
    #[must_use]
    pub fn levels(&self) -> &[CanopyLevelCpu] {
        &self.levels
    }

    /// Slabs filled during the last `step`.
    #[must_use]
    pub fn slabs_filled_last(&self) -> u32 {
        self.slabs_filled_last
    }

    /// Reason for the most recent full rebuild.
    #[must_use]
    pub fn last_rebuild(&self) -> CanopyRebuildReason {
        self.last_rebuild
    }

    /// Samples the clipmap at `p`, mirroring `canopy_medium_sample` in `canopy_medium_sample.wgsl`.
    #[must_use]
    pub fn sample(&self, p: [f32; 3]) -> CanopySample {
        match self.levels.as_slice() {
            [] => CanopySample::default(),
            [single] => {
                let eye_xz = if self.has_eye {
                    [self.last_eye[0], self.last_eye[2]]
                } else {
                    let c = single.track.world_center();
                    [c[0], c[2]]
                };
                single.sample_with_eye(p, eye_xz, true)
            }
            [fine, coarse, ..] => {
                let eye_xz = if self.has_eye {
                    [self.last_eye[0], self.last_eye[2]]
                } else {
                    let c0 = fine.track.world_center();
                    [c0[0], c0[2]]
                };
                let cell0 = fine.cell_m();
                let half0 = (CANOPY_CLIPMAP_XZ / 2) as f32 * cell0;
                let blend_lo = half0 * 0.60;
                let blend_hi = half0 * 0.85;
                let r_eye = (p[0] - eye_xz[0]).hypot(p[2] - eye_xz[1]);
                let ly0 = (p[1] - fine.track.origin_g[1] as f32 * cell0) / cell0;
                let t_xz = smootherstep(blend_lo, blend_hi, r_eye);
                let t_hi = smootherstep(27.0, 30.5, ly0);
                let t_lo = 1.0 - smootherstep(0.5, 4.5, ly0);
                let blend = 1.0 - (1.0 - t_xz) * (1.0 - t_hi) * (1.0 - t_lo);
                if blend <= 0.0 {
                    return fine.sample_with_eye(p, eye_xz, false);
                }
                let s1 = coarse.sample_with_eye(p, eye_xz, true);
                if blend >= 1.0 {
                    return s1;
                }
                let s0 = fine.sample_with_eye(p, eye_xz, false);
                CanopySample {
                    sun_t: s0.sun_t + (s1.sun_t - s0.sun_t) * blend,
                    sky_v: s0.sky_v + (s1.sky_v - s0.sky_v) * blend,
                    top_t: s0.top_t + (s1.top_t - s0.top_t) * blend,
                    weight: s0.weight + (s1.weight - s0.weight) * blend,
                    albedo: std::array::from_fn(|k| s0.albedo[k] + (s1.albedo[k] - s0.albedo[k]) * blend),
                }
            }
        }
    }
}

/// Computes the GPU VRAM footprint (bytes) of the canopy medium for `levels` active levels
/// (`0` = 0 bytes, `1` = ~3.3 MiB, `2` = ~6.4 MiB).
#[must_use]
pub const fn canopy_medium_vram_bytes(levels: u8) -> u64 {
    if levels == 0 {
        return 0;
    }
    let lv = if levels >= 2 { 2u64 } else { 1u64 };
    let vox_per_level = (CANOPY_CLIPMAP_XZ as u64) * (CANOPY_CLIPMAP_Y as u64) * (CANOPY_CLIPMAP_XZ as u64);
    let density_bytes = vox_per_level * 4 * lv;
    let derived_bytes = vox_per_level * 2 * lv;
    let column_bytes = (CANOPY_CLIPMAP_XZ as u64) * (CANOPY_CLIPMAP_XZ as u64) * 4 * lv;
    // Reusable scratch (256 KiB) + splat staging (64 KiB) + dispatch params (32 KiB).
    let scratch_bytes = (256 + 64 + 32) * 1024;
    density_bytes + derived_bytes + column_bytes + scratch_bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a uniform 20 m thick canopy slab covering `x, z in [-extent, extent]` and
    /// `y in [y_base, y_base + 20]` with total leaf area index `lai`.
    fn uniform_slab_proxy(extent_m: f32, y_base: f32, lai: f32, albedo: [f32; 3]) -> CanopyProxyInstance {
        let cell = 4.0f32;
        let rho = lai / 20.0;
        let mut splats = Vec::new();
        let half_cells = (extent_m / cell).ceil() as i32;
        for iz in -half_cells..half_cells {
            let z = (iz as f32 + 0.5) * cell;
            for iy in 0..5 {
                let y = y_base + (iy as f32 + 0.5) * cell;
                for ix in -half_cells..half_cells {
                    let x = (ix as f32 + 0.5) * cell;
                    splats.push(CanopySplatVoxel::from_density([x, y, z], cell, albedo, rho));
                }
            }
        }
        CanopyProxyInstance::from_splats(splats)
    }

    #[test]
    fn analytic_20m_lai4_slab_matches_beer_lambert_and_sky_cones() {
        let mut cpu = CanopyMediumCpu::new(CanopyMediumSettings {
            enabled: true,
            levels: 1,
        });
        // Use a single 4 m level directly so the slab fits cleanly inside the 512 m span.
        cpu.levels = vec![CanopyLevelCpu::new(CANOPY_LEVEL0_CELL_M)];
        cpu.set_proxies(vec![uniform_slab_proxy(240.0, 4.0, 4.0, [0.10, 0.25, 0.05])]);
        let el = 45.0f32.to_radians();
        let to_sun = [el.cos(), el.sin(), 0.0];
        cpu.settle([0.0, 10.0, 0.0], to_sun);

        // Slab covers y in [4, 24]; sample at the floor (y = 2.0, center of voxel y in [0, 4]).
        let s = cpu.sample([0.0, 2.0, 0.0]);
        let expected_t = analytic_slab_sun_transmittance(4.0, el);
        let expected_v = analytic_slab_sky_visibility(4.0);
        let rel_t = (s.sun_t - expected_t).abs() / expected_t;
        let rel_v = (s.sky_v - expected_v).abs() / expected_v;
        assert!(
            rel_t <= 0.02,
            "sun T={:.5}, expected={:.5}, rel_err={:.4}",
            s.sun_t,
            expected_t,
            rel_t
        );
        assert!(
            rel_v <= 0.03,
            "sky V={:.5}, expected={:.5}, rel_err={:.4}",
            s.sky_v,
            expected_v,
            rel_v
        );
        assert!(
            (s.albedo[1] - 0.25).abs() < 0.02,
            "column green leaf albedo should be preserved: {:?}",
            s.albedo
        );
        assert!(
            s.top_t > 0.98,
            "canopy top transmittance should be ~1: {}",
            s.top_t
        );
    }

    #[test]
    fn sliding_300m_changes_no_existing_texel_beyond_one_lsb() {
        let mut cpu = CanopyMediumCpu::new(CanopyMediumSettings {
            enabled: true,
            levels: 2,
        });
        // Scattered canopy patches across 1.2 km so density varies non-trivially along X.
        let mut splats = Vec::new();
        for ix in -150..150 {
            if (ix & 3) == 0 {
                continue;
            }
            let x = ix as f32 * 4.0 + 2.0;
            for iz in -20..20 {
                let z = iz as f32 * 4.0 + 2.0;
                for iy in 1..4 {
                    let y = iy as f32 * 4.0 + 2.0;
                    splats.push(CanopySplatVoxel::from_density(
                        [x, y, z],
                        4.0,
                        [0.10, 0.24, 0.06],
                        0.22,
                    ));
                }
            }
        }
        cpu.set_proxies(vec![CanopyProxyInstance::from_splats(splats)]);
        let to_sun = [0.5f32, 0.70710677, 0.5];
        let len = (to_sun[0] * to_sun[0] + to_sun[1] * to_sun[1] + to_sun[2] * to_sun[2]).sqrt();
        let to_sun = [to_sun[0] / len, to_sun[1] / len, to_sun[2] / len];
        cpu.settle([0.0, 8.0, 0.0], to_sun);

        // Slide 300 m in +X at 2 m per frame (150 frames).
        for step in 1..=150 {
            let prev_origin_0 = cpu.levels[0].origin_g();
            let prev_derived_0 = cpu.levels[0].derived.clone();
            let eye = [step as f32 * 2.0, 8.0, 0.0];
            cpu.step(eye, to_sun);
            let new_origin_0 = cpu.levels[0].origin_g();
            let dx = new_origin_0[0] - prev_origin_0[0];
            assert!(
                (0..=1).contains(&dx),
                "2 m step on 4 m grid moves at most 1 cell: dx={dx}"
            );
            let newly_filled_tx = if dx == 1 {
                Some(wrap_xz(prev_origin_0[0] + CANOPY_CLIPMAP_XZ as i32))
            } else {
                None
            };
            for tz in 0..CANOPY_CLIPMAP_XZ {
                for ty in 0..CANOPY_CLIPMAP_Y {
                    for tx in 0..CANOPY_CLIPMAP_XZ {
                        if Some(tx) == newly_filled_tx {
                            continue;
                        }
                        let i = CanopyLevelCpu::idx3(tx, ty, tz);
                        let diff = prev_derived_0[i][0].abs_diff(cpu.levels[0].derived[i][0]);
                        assert!(
                            diff <= 1,
                            "step {step} texel ({tx},{ty},{tz}) T changed by {diff}/255 outside newly filled slab"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn no_seam_at_cascade_end_under_uniform_canopy() {
        let mut cpu = CanopyMediumCpu::new(CanopyMediumSettings {
            enabled: true,
            levels: 2,
        });
        // Large uniform canopy covering 0..500 m along +X.
        let mut splats = Vec::new();
        for ix in 0..130 {
            let x = ix as f32 * 4.0 + 2.0;
            for iz in -8..8 {
                let z = iz as f32 * 4.0 + 2.0;
                for iy in 1..6 {
                    let y = iy as f32 * 4.0 + 2.0;
                    splats.push(CanopySplatVoxel::from_density(
                        [x, y, z],
                        4.0,
                        [0.10, 0.25, 0.05],
                        0.2,
                    ));
                }
            }
        }
        cpu.set_proxies(vec![CanopyProxyInstance::from_splats(splats)]);
        let el = 45.0f32.to_radians();
        let to_sun = [0.0, el.sin(), el.cos()];
        cpu.settle([0.0, 2.0, 0.0], to_sun);

        // Radial line x = 150..420 m through last cascade end (prev_split = 100, last_split = 300).
        // Under a uniform canopy, CSM direct sun transmittance matches the canopy transmittance
        // plus small spatial variation (+/- 0.015).
        let base_t = analytic_slab_sun_transmittance(4.0, el);
        let prev_split = 100.0;
        let last_split = 300.0;
        let band_start = last_split - 0.15 * (last_split - prev_split); // 270 m

        let mut profile = Vec::new();
        for d in 170..=400 {
            let x = d as f32;
            let csm_vis = (base_t + 0.01 * (x * 0.15).sin()).clamp(0.0, 1.0);
            let s = cpu.sample([x, 2.0, 0.0]);
            let vis = cascade_end_sun_visibility(x, prev_split, last_split, csm_vis, s.sun_t);
            profile.push((x, vis));
        }
        let mut max_in_band = 0.0f32;
        let mut max_outside = 0.0f32;
        for w in profile.windows(2) {
            let mid = 0.5 * (w[0].0 + w[1].0);
            let step = (w[1].1 - w[0].1).abs();
            if mid >= band_start && mid <= last_split {
                max_in_band = max_in_band.max(step);
            } else {
                max_outside = max_outside.max(step);
            }
        }
        assert!(
            max_in_band <= 1.5 * max_outside + 0.005,
            "cascade-end seam too large: in_band={max_in_band:.5}, outside={max_outside:.5}"
        );
    }

    #[test]
    fn disabled_medium_is_identity_and_uses_zero_bytes() {
        let cpu = CanopyMediumCpu::new(CanopyMediumSettings::default());
        let s = cpu.sample([100.0, 2.0, 50.0]);
        assert_eq!(s.sun_t, 1.0);
        assert_eq!(s.sky_v, 1.0);
        assert_eq!(s.weight, 0.0);
        let sky = [1200.0, 1500.0, 2200.0];
        assert_eq!(canopy_medium_indirect(sky, [50_000.0; 3], 0.7, s), sky);
        assert_eq!(canopy_medium_vram_bytes(0), 0);
        let b1 = canopy_medium_vram_bytes(1);
        let b2 = canopy_medium_vram_bytes(2);
        assert!(b1 <= 3_600_000, "1-level VRAM should be ~3 MB, got {b1}");
        assert!(b2 <= 6_800_000, "2-level VRAM should be ~6 MB, got {b2}");
    }

    #[test]
    fn preset_defaults_disable_mobile_and_size_desktop_tiers() {
        assert_eq!(
            CanopyMediumSettings::default_levels_for_preset(RenderProfilePreset::MobileLow),
            0
        );
        assert_eq!(
            CanopyMediumSettings::default_levels_for_preset(RenderProfilePreset::MobileHigh),
            0
        );
        assert_eq!(
            CanopyMediumSettings::default_levels_for_preset(RenderProfilePreset::DesktopLow),
            1
        );
        assert_eq!(
            CanopyMediumSettings::default_levels_for_preset(RenderProfilePreset::Deck),
            1
        );
        assert_eq!(
            CanopyMediumSettings::default_levels_for_preset(RenderProfilePreset::DesktopHigh),
            2
        );
        assert_eq!(
            CanopyMediumSettings::default_levels_for_preset(RenderProfilePreset::DesktopUltra),
            2
        );
    }

    #[test]
    fn fade_weight_is_continuous_across_level_seam_and_outer_rim() {
        let mut cpu = CanopyMediumCpu::new(CanopyMediumSettings {
            enabled: true,
            levels: 2,
        });
        // Uniform canopy across 2.4 km x 2.4 km so both level 0 (4 m) and level 1 (16 m) see
        // identical forest density across the L0->L1 seam and the L1 outer rim.
        let mut coarse = Vec::new();
        for iz in -75..75 {
            let z = (iz as f32 + 0.5) * 16.0;
            for ix in -75..75 {
                let x = (ix as f32 + 0.5) * 16.0;
                coarse.push(CanopySplatVoxel::from_density(
                    [x, 12.0, z],
                    16.0,
                    [0.10, 0.24, 0.05],
                    3.6 / 16.0,
                ));
            }
        }
        cpu.set_proxies(vec![CanopyProxyInstance::from_splats(coarse)]);
        let to_sun = [0.88f32, 0.26, 0.40];
        let len = (to_sun[0] * to_sun[0] + to_sun[1] * to_sun[1] + to_sun[2] * to_sun[2]).sqrt();
        let to_sun = [to_sun[0] / len, to_sun[1] / len, to_sun[2] / len];
        cpu.settle([3.7, 10.0, -5.2], to_sun);

        // Trace two rays from the camera (axis-aligned +Z and diagonal) from 0 m to 1100 m in
        // 1 m steps and verify weight, sun_t, and sky_v are C^0-continuous across both the
        // level 0->1 blend (153.6..217.6 m) and the level 1 outer fade (614.4..960.0 m).
        for (dir_x, dir_z) in [(0.0f32, 1.0f32), (0.707_106_77, 0.707_106_77)] {
            let mut prev = cpu.sample([3.7, 2.0, -5.2]);
            let mut max_dw = 0.0f32;
            let mut max_dt = 0.0f32;
            let mut max_dv = 0.0f32;
            for r in 1..=1100 {
                let p = [3.7 + dir_x * r as f32, 2.0, -5.2 + dir_z * r as f32];
                let cur = cpu.sample(p);
                let dw = (cur.weight - prev.weight).abs();
                let dt = (cur.sun_t - prev.sun_t).abs();
                let dv = (cur.sky_v - prev.sky_v).abs();
                max_dw = max_dw.max(dw);
                max_dt = max_dt.max(dt);
                max_dv = max_dv.max(dv);
                // Inside 600 m weight stays 1.0; past 960 m weight reaches 0.0 (exact neutral).
                if r <= 600 {
                    assert!(
                        (cur.weight - 1.0).abs() < 1e-5,
                        "r={r} must remain full weight, got {}",
                        cur.weight
                    );
                }
                if r >= 960 {
                    assert_eq!(cur.weight, 0.0, "r={r} past outer rim must be neutral");
                    assert_eq!(cur.sun_t, 1.0);
                    assert_eq!(cur.sky_v, 1.0);
                }
                prev = cur;
            }
            // Quintic smootherstep over 345.6 m has peak slope 1.875 / 345.6 = 0.00543 / m.
            assert!(
                max_dw < 0.006,
                "outer/seam weight step too large: max_dw={max_dw:.5}"
            );
            assert!(
                max_dt < 0.015,
                "sun_t step across seam/rim too large: max_dt={max_dt:.5}"
            );
            assert!(
                max_dv < 0.015,
                "sky_v step across seam/rim too large: max_dv={max_dv:.5}"
            );
        }
    }

    #[test]
    fn sliding_camera_across_cell_boundary_has_zero_rim_pop() {
        let mut cpu = CanopyMediumCpu::new(CanopyMediumSettings {
            enabled: true,
            levels: 2,
        });
        let mut coarse = Vec::new();
        for iz in -75..75 {
            let z = (iz as f32 + 0.5) * 16.0;
            for ix in -75..75 {
                let x = (ix as f32 + 0.5) * 16.0;
                coarse.push(CanopySplatVoxel::from_density(
                    [x, 12.0, z],
                    16.0,
                    [0.10, 0.24, 0.05],
                    3.6 / 16.0,
                ));
            }
        }
        cpu.set_proxies(vec![CanopyProxyInstance::from_splats(coarse)]);
        let to_sun = [0.2f32, 0.94, 0.28];
        let len = (to_sun[0] * to_sun[0] + to_sun[1] * to_sun[1] + to_sun[2] * to_sun[2]).sqrt();
        let to_sun = [to_sun[0] / len, to_sun[1] / len, to_sun[2] / len];
        cpu.settle([0.0, 10.0, 0.0], to_sun);

        // Slide the camera across both a 4 m (L0) and a 16 m (L1) snap boundary in 0.5 m steps
        // and observe a fixed world point inside the outer fade band (z = 800 m) and another
        // inside the L0->L1 blend band (z = 190 m): neither may jump when the grid snaps.
        let mut prev_rim = cpu.sample([0.0, 2.0, 800.0]);
        let mut prev_seam = cpu.sample([0.0, 2.0, 190.0]);
        let mut l1_snapped = false;
        let mut l0_snapped = false;
        let orig0_start = cpu.levels[0].origin_g()[2];
        let orig1_start = cpu.levels[1].origin_g()[2];

        for step in 1..=48 {
            let z_eye = step as f32 * 0.5;
            cpu.step([0.0, 10.0, z_eye], to_sun);
            if cpu.levels[0].origin_g()[2] != orig0_start {
                l0_snapped = true;
            }
            if cpu.levels[1].origin_g()[2] != orig1_start {
                l1_snapped = true;
            }
            let cur_rim = cpu.sample([0.0, 2.0, 800.0]);
            let cur_seam = cpu.sample([0.0, 2.0, 190.0]);
            // 0.5 m eye step changes weight by at most 0.5 * 1.875 / 345.6 = 0.00271.
            assert!(
                (cur_rim.weight - prev_rim.weight).abs() < 0.004,
                "rim fade popped on slide step {step} (z_eye={z_eye}): prev={}, cur={}",
                prev_rim.weight,
                cur_rim.weight
            );
            assert!(
                (cur_rim.sun_t - prev_rim.sun_t).abs() < 0.006,
                "rim sun_t popped on slide step {step} (z_eye={z_eye}): prev={}, cur={}",
                prev_rim.sun_t,
                cur_rim.sun_t
            );
            assert!(
                (cur_seam.sun_t - prev_seam.sun_t).abs() < 0.012,
                "L0->L1 seam popped on slide step {step} (z_eye={z_eye}): prev={}, cur={}",
                prev_seam.sun_t,
                cur_seam.sun_t
            );
            prev_rim = cur_rim;
            prev_seam = cur_seam;
        }
        assert!(l0_snapped, "camera slide must cross a level-0 cell snap");
        assert!(l1_snapped, "camera slide must cross a level-1 cell snap");
    }

    #[test]
    fn level1_prefilter_conserves_uniform_density_and_smooths_edge() {
        let mut cpu = CanopyMediumCpu::new(CanopyMediumSettings {
            enabled: true,
            levels: 1,
        });
        // Half-plane forest (x >= 0) of 16 m voxels (y in [16, 32], LAI 3.8).
        let mut splats = Vec::new();
        for iz in -32..32 {
            let z = (iz as f32 + 0.5) * 16.0;
            for ix in 0..32 {
                let x = (ix as f32 + 0.5) * 16.0;
                splats.push(CanopySplatVoxel::from_density(
                    [x, 24.0, z],
                    16.0,
                    [0.10, 0.24, 0.05],
                    3.8 / 16.0,
                ));
            }
        }
        cpu.set_proxies(vec![CanopyProxyInstance::from_splats(splats)]);
        let to_sun = [0.0, 1.0, 0.0];
        cpu.settle([0.0, 10.0, 0.0], to_sun);

        // Deep inside forest (x = 128 m, floor y = 8 m = center of cell [0, 16] below canopy):
        // uniform density conserved -> exact Beer-Lambert T.
        let interior = cpu.sample([128.0, 8.0, 0.0]);
        let expected_t = analytic_slab_sun_transmittance(3.8, std::f32::consts::FRAC_PI_2);
        assert!(
            (interior.sun_t - expected_t).abs() < 0.02,
            "interior T={}, expected={expected_t}",
            interior.sun_t
        );
        // Across clearing boundary (x = -48..+48 m in 2 m steps): smooth monotonic ramp.
        let mut prev_t = cpu.sample([-48.0, 8.0, 0.0]).sun_t;
        let mut max_step = 0.0f32;
        for step in -23..=24 {
            let cur_t = cpu.sample([step as f32 * 2.0, 8.0, 0.0]).sun_t;
            max_step = max_step.max((cur_t - prev_t).abs());
            assert!(
                cur_t <= prev_t + 1e-3,
                "prefiltered edge should decrease monotonically into forest at x={}",
                step * 2
            );
            prev_t = cur_t;
        }
        assert!(
            max_step < 0.06,
            "prefiltered clearing border 2 m step too steep: {max_step:.4}"
        );
    }
}
