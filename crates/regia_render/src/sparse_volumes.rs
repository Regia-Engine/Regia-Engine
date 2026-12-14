// SPDX-License-Identifier: MPL-2.0
//! In-memory sparse 8³ brick volumes and their CPU traversal mirror (ADR-11222).
//!
//! CPU storage keeps 8³ RGBA32F cores (extinction, then RGB emission per meter). GPU upload
//! generates 10³ atlas bricks with a one-voxel apron. The dense index uses 1-based brick ids,
//! zero for empty; the CPU asset never duplicates the apron payload.
//! Sources: Museth, VDB (2013), hierarchy idea; Amanatides & Woo (1987), grid traversal;
//! Beer–Lambert segment integration. Original code, no external implementation ported.

use regia_app::prelude::*;
use regia_core::math::{IVec3, Vec3};
use std::sync::Arc;

pub(crate) mod gpu;

/// Interior brick edge in voxels.
pub const BRICK_EDGE: u32 = 8;
/// Stored brick edge, including a one-voxel apron on both sides.
pub const STORED_EDGE: usize = 10;
/// Most samples a dense input may hold (256³).
pub const MAX_VOXELS: usize = 256 * 256 * 256;

/// Invalid dimensions, field values or coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid sparse volume: {0}")]
pub struct VolumeError(
    /// Stable lowercase reason code, suitable for agent error data.
    pub &'static str,
);

/// Immutable, world-aligned density and emission field; share with [`SparseVolumeInstance`].
#[derive(Debug)]
pub struct SparseVolume {
    dims: [u32; 3],
    origin: Vec3,
    voxel_size: f32,
    brick_dims: [u32; 3],
    index: Vec<u32>,
    bricks: Vec<[f32; 4]>,
}

fn flat(p: [u32; 3], dims: [u32; 3]) -> usize {
    (p[0] + dims[0] * (p[1] + dims[1] * p[2])) as usize
}

fn checked_dims(dims: [u32; 3], origin: Vec3, dx: f32) -> Result<usize, VolumeError> {
    let count = dims
        .into_iter()
        .try_fold(1usize, |n, d| n.checked_mul(d as usize));
    if dims.contains(&0) || dims.iter().any(|d| *d > 256) || count.is_none_or(|n| n > MAX_VOXELS) {
        return Err(VolumeError("volume_bad_dimensions"));
    }
    if !origin.is_finite()
        || !dx.is_finite()
        || dx <= 0.0
        || !(origin + Vec3::from_array(dims.map(|d| d as f32)) * dx).is_finite()
    {
        return Err(VolumeError("volume_bad_bounds"));
    }
    let max = origin + Vec3::from_array(dims.map(|d| d as f32)) * dx;
    if !max.cmpgt(origin).all() {
        return Err(VolumeError("volume_bad_bounds"));
    }
    Ok(count.unwrap_or(0))
}

impl SparseVolume {
    /// Builds from x-fastest RGBA (extinction, emission R/G/B), with zero outside the grid.
    ///
    /// # Errors
    /// Rejects invalid extents, over 256³ total samples, length mismatch, negative or nonfinite values.
    #[tracing::instrument(skip_all)]
    pub fn from_dense(
        dims: [u32; 3],
        origin: Vec3,
        voxel_size: f32,
        dense: &[[f32; 4]],
    ) -> Result<Self, VolumeError> {
        let count = checked_dims(dims, origin, voxel_size)?;
        if dense.len() != count || dense.iter().flatten().any(|v| !v.is_finite() || *v < 0.0) {
            return Err(VolumeError("volume_bad_field"));
        }
        let brick_dims = dims.map(|d| d.div_ceil(BRICK_EDGE));
        let mut result = Self {
            dims,
            origin,
            voxel_size,
            brick_dims,
            index: vec![0; flat(brick_dims.map(|d| d - 1), brick_dims) + 1],
            bricks: Vec::new(),
        };
        let voxel = |p: IVec3| {
            if p.min_element() < 0 || p.to_array().into_iter().zip(dims).any(|(p, d)| p >= d as i32) {
                [0.0; 4]
            } else {
                dense[flat(p.to_array().map(|v| v as u32), dims)]
            }
        };
        for z in 0..brick_dims[2] {
            for y in 0..brick_dims[1] {
                for x in 0..brick_dims[0] {
                    let b = [x, y, z];
                    let start = IVec3::new(x as i32, y as i32, z as i32) * 8;
                    let occupied = (0..512).any(|i| {
                        voxel(start + IVec3::new(i % 8, i / 8 % 8, i / 64))
                            .iter()
                            .any(|v| *v > 0.0)
                    });
                    if !occupied {
                        continue;
                    }
                    result.index[flat(b, brick_dims)] = (result.bricks.len() / 512 + 1) as u32;
                    for k in 0..8 {
                        for j in 0..8 {
                            for i in 0..8 {
                                result.bricks.push(voxel(start + IVec3::new(i, j, k)));
                            }
                        }
                    }
                }
            }
        }
        result.bricks.shrink_to_fit();
        Ok(result)
    }

    /// Converts density and temperature samples to a sparse emissive field. The blackbody
    /// table gives normalized linear RGB; `emission_scale * density` sets emitted radiance/m.
    ///
    /// # Errors
    /// Invalid dimensions, bounds, lengths, temperature, density or emission scale.
    #[tracing::instrument(skip_all)]
    pub fn from_temperature(
        dims: [u32; 3],
        origin: Vec3,
        voxel_size: f32,
        density: &[f32],
        kelvin: &[f32],
        emission_scale: f32,
    ) -> Result<Self, VolumeError> {
        let count = checked_dims(dims, origin, voxel_size)?;
        if density.len() != count
            || kelvin.len() != count
            || !emission_scale.is_finite()
            || emission_scale < 0.0
        {
            return Err(VolumeError("volume_bad_field"));
        }
        let dense = density
            .iter()
            .zip(kelvin)
            .map(|(&rho, &temperature)| {
                if !rho.is_finite() || rho < 0.0 {
                    return Err(VolumeError("volume_bad_field"));
                }
                let color = blackbody_emission(temperature, emission_scale * rho)?;
                Ok([rho, color[0], color[1], color[2]])
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_dense(dims, origin, voxel_size, &dense)
    }

    /// Deposits particle masses onto cell centers with conservative trilinear weights.
    /// `origin` is the input domain's minimum corner; the returned field's origin is its first
    /// cell center. Boundary taps clamp to the boundary voxel, preserving mass on a one-cell axis.
    ///
    /// # Errors
    /// Invalid bounds, nonfinite/out-of-bounds points, or negative/nonfinite mass.
    #[tracing::instrument(skip_all)]
    pub fn from_points(
        dims: [u32; 3],
        origin: Vec3,
        voxel_size: f32,
        points: impl IntoIterator<Item = Vec3>,
        mass: f32,
    ) -> Result<Self, VolumeError> {
        let count = checked_dims(dims, origin, voxel_size)?;
        if !mass.is_finite() || mass < 0.0 {
            return Err(VolumeError("volume_bad_field"));
        }
        let mut dense = vec![[0.0; 4]; count];
        for point in points {
            let local = (point - origin) / voxel_size;
            if !local.is_finite()
                || local.min_element() < 0.0
                || local.to_array().into_iter().zip(dims).any(|(p, d)| p > d as f32)
            {
                return Err(VolumeError("volume_bad_point"));
            }
            let p = local - Vec3::splat(0.5);
            let base = p.floor().as_ivec3();
            let f = p - p.floor();
            for z in 0..2 {
                for y in 0..2 {
                    for x in 0..2 {
                        let q = (base + IVec3::new(x, y, z)).to_array();
                        let q = std::array::from_fn(|a| q[a].clamp(0, dims[a] as i32 - 1) as u32);
                        let w = if x == 0 { 1.0 - f.x } else { f.x }
                            * if y == 0 { 1.0 - f.y } else { f.y }
                            * if z == 0 { 1.0 - f.z } else { f.z };
                        dense[flat(q, dims)][0] += w * mass;
                    }
                }
            }
        }
        Self::from_dense(dims, origin + Vec3::splat(voxel_size * 0.5), voxel_size, &dense)
    }

    /// Grid dimensions.
    #[must_use]
    pub fn dimensions(&self) -> [u32; 3] {
        self.dims
    }
    /// Position of voxel (0,0,0); sampling coordinates are in units of voxels.
    #[must_use]
    pub fn origin(&self) -> Vec3 {
        self.origin
    }
    /// Distance between samples, meters.
    #[must_use]
    pub fn voxel_size(&self) -> f32 {
        self.voxel_size
    }
    /// Number of nonempty core bricks.
    #[must_use]
    pub fn brick_count(&self) -> usize {
        self.bricks.len() / 512
    }
    /// CPU payload bytes: index grid and core voxels. GPU aprons and atlas padding are separate.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.index.len() * 4 + self.bricks.len() * 16
    }
    /// Sum of the core extinction samples (aprons excluded).
    #[must_use]
    pub fn total_density(&self) -> f64 {
        self.bricks.iter().map(|v| f64::from(v[0])).sum()
    }
    fn voxel(&self, p: IVec3) -> [f32; 4] {
        if p.min_element() < 0
            || p.to_array()
                .into_iter()
                .zip(self.dims)
                .any(|(p, d)| p >= d as i32)
        {
            return [0.0; 4];
        }
        let p = p.to_array().map(|v| v as u32);
        let brick = self.index[flat(p.map(|v| v / 8), self.brick_dims)];
        if brick == 0 {
            return [0.0; 4];
        }
        let q = p.map(|v| (v % 8) as usize);
        self.bricks[(brick as usize - 1) * 512 + q[0] + 8 * (q[1] + 8 * q[2])]
    }
    /// Trilinear sample in voxel coordinates, with zero outside. Correct across empty brick seams.
    #[must_use]
    pub fn sample(&self, p: Vec3) -> [f32; 4] {
        if !p.is_finite()
            || p.min_element() < -1.0
            || p.to_array().into_iter().zip(self.dims).any(|(p, d)| p > d as f32)
        {
            return [0.0; 4];
        }
        let base = p.floor().as_ivec3();
        let f = p - p.floor();
        let mut out = [0.0; 4];
        for z in 0..2 {
            for y in 0..2 {
                for x in 0..2 {
                    let v = self.voxel(base + IVec3::new(x, y, z));
                    let w = if x == 0 { 1.0 - f.x } else { f.x }
                        * if y == 0 { 1.0 - f.y } else { f.y }
                        * if z == 0 { 1.0 - f.z } else { f.z };
                    for (out, v) in out.iter_mut().zip(v) {
                        *out += w * v;
                    }
                }
            }
        }
        out
    }
}

/// World-aligned field on an entity. Immutable assets may be shared across entities.
#[derive(Component, Debug, Clone)]
pub struct SparseVolumeInstance {
    /// Sparse extinction and emission data.
    pub field: Arc<SparseVolume>,
    /// Single-scattering albedo, clamped to 0..1 at rendering.
    pub albedo: [f32; 3],
    /// Henyey–Greenstein asymmetry, clamped to -0.99..0.99 at rendering.
    pub asymmetry: f32,
}

/// March settings; resource optional, defaults used when absent.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeQuality {
    /// Nominal integration step budget across the volume span (1..8192).
    /// Traversal integrates at least once per intersected occupied brick.
    pub steps: u32,
    /// Coarse sun transmittance texture edge (1..64).
    pub shadow_res: u32,
}
impl Default for VolumeQuality {
    fn default() -> Self {
        Self {
            steps: 512,
            shadow_res: 16,
        }
    }
}

/// CPU traversal counters and AOV. Voxel counters never include skipped empty bricks.
#[derive(Debug, Clone, Copy)]
pub struct VolumeMarch {
    /// Beer–Lambert beam transmittance.
    pub transmittance: f32,
    /// Integrated RGB emission.
    pub emission: [f32; 3],
    /// Nonempty brick intervals entered.
    pub occupied_bricks: u32,
    /// Empty brick intervals skipped.
    pub empty_bricks: u32,
    /// Fixed-step field evaluations inside occupied bricks.
    pub voxel_samples: u32,
}

pub(crate) fn interval(origin: Vec3, dir: Vec3, min: Vec3, max: Vec3, limit: f32) -> Option<(f32, f32)> {
    let mut lo = 0.0f32;
    let mut hi = limit;
    for a in 0..3 {
        if dir[a].abs() < 1e-12 {
            if origin[a] < min[a] || origin[a] >= max[a] {
                return None;
            }
        } else {
            let t0 = (min[a] - origin[a]) / dir[a];
            let t1 = (max[a] - origin[a]) / dir[a];
            lo = lo.max(t0.min(t1));
            hi = hi.min(t0.max(t1));
        }
    }
    (hi > lo).then_some((lo, hi))
}

/// DDA through bricks, midpoint integration in occupied intervals and early exit at T < 1e-5.
/// Invalid rays return a transparent result. Direction is normalized so `limit` is meters.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn march(
    field: &SparseVolume,
    origin: Vec3,
    direction: Vec3,
    limit: f32,
    quality: VolumeQuality,
) -> VolumeMarch {
    integrate(field, origin, direction, limit, quality, |_, v, _| {
        [v[1], v[2], v[3]]
    })
}

fn integrate(
    field: &SparseVolume,
    origin: Vec3,
    direction: Vec3,
    limit: f32,
    quality: VolumeQuality,
    source: impl Fn(Vec3, [f32; 4], Vec3) -> [f32; 3],
) -> VolumeMarch {
    let mut out = VolumeMarch {
        transmittance: 1.0,
        emission: [0.0; 3],
        occupied_bricks: 0,
        empty_bricks: 0,
        voxel_samples: 0,
    };
    let dir = direction.normalize_or_zero();
    if !origin.is_finite() || !dir.is_finite() || dir == Vec3::ZERO || !limit.is_finite() || limit <= 0.0 {
        return out;
    }
    let p = (origin - field.origin) / field.voxel_size;
    let d = dir / field.voxel_size;
    let Some((mut t, end)) = interval(
        p,
        d,
        Vec3::ZERO,
        Vec3::from_array(field.dims.map(|d| d as f32)),
        limit,
    ) else {
        return out;
    };
    let step = ((end - t) / quality.steps.clamp(1, 8192) as f32).max(field.voxel_size * 0.25);
    while t < end && out.transmittance > 1e-5 {
        let point = p + d * (t + 1e-5 * field.voxel_size);
        let b = (point / 8.0).floor().as_ivec3().to_array();
        let b = std::array::from_fn(|a| b[a].clamp(0, field.brick_dims[a] as i32 - 1) as u32);
        let mut next = end;
        for a in 0..3 {
            if d[a].abs() > 1e-12 {
                let boundary = if d[a] > 0.0 { (b[a] + 1) * 8 } else { b[a] * 8 };
                let exit = (boundary as f32 - p[a]) / d[a];
                if exit > t {
                    next = next.min(exit);
                }
            }
        }
        if next <= t {
            break;
        }
        if field.index[flat(b, field.brick_dims)] == 0 {
            out.empty_bricks += 1;
            t = next;
            continue;
        }
        out.occupied_bricks += 1;
        while t < next && out.transmittance > 1e-5 {
            let dt = step.min(next - t);
            if t + dt <= t {
                return out;
            }
            let v = field.sample(p + d * (t + 0.5 * dt));
            let tau = v[0] * dt;
            let tr = (-tau).exp();
            let weight = out.transmittance * if v[0] > 1e-8 { (1.0 - tr) / v[0] } else { dt };
            let radiance = source(origin + dir * (t + 0.5 * dt), v, dir);
            for (c, e) in out.emission.iter_mut().zip(radiance) {
                *c += weight * e;
            }
            out.transmittance *= tr;
            out.voxel_samples += 1;
            t += dt;
        }
    }
    out
}

impl crate::FrameRenderer {
    /// Last available GPU time for the sparse march passes, excluding coarse sun-shadow work.
    /// None before a completed timestamp sample, with no active fields, or without timestamp support.
    #[must_use]
    pub fn sparse_volume_march_ms(&self) -> Option<f32> {
        self.sparse_volumes.march_ms()
    }

    /// Installs the current world-aligned fields. An empty slice performs no GPU work.
    /// Single-sample linear HDR frames composite them after the outdoor atmosphere, cloud and fog
    /// passes.
    pub fn set_sparse_volumes(&mut self, instances: &[SparseVolumeInstance], quality: VolumeQuality) {
        if self.sparse_volumes.set(instances, quality) {
            self.camera_cut();
        }
    }
}

/// Normalized linear RGB blackbody table (900–3500 K), scaled to emission per meter.
/// Uses Regia's VFX blackbody stops (Planck radiance, CIE XYZ and linear sRGB, ADR-11222).
///
/// # Errors
/// Nonfinite or negative temperature/scale, or overflowed scaled emission.
pub fn blackbody_emission(kelvin: f32, scale: f32) -> Result<[f32; 3], VolumeError> {
    const STOPS: [(f32, [f32; 3]); 8] = [
        (900.0, [1.0, 0.0089, 0.0]),
        (1100.0, [1.0, 0.0503, 0.0]),
        (1300.0, [1.0, 0.0968, 0.0]),
        (1500.0, [1.0, 0.1452, 0.0]),
        (1800.0, [1.0, 0.2184, 0.0]),
        (2200.0, [1.0, 0.3131, 0.0281]),
        (2700.0, [1.0, 0.4231, 0.0996]),
        (3500.0, [1.0, 0.5768, 0.2605]),
    ];
    if !kelvin.is_finite() || kelvin < 0.0 || !scale.is_finite() || scale < 0.0 {
        return Err(VolumeError("volume_bad_field"));
    }
    let t = kelvin.clamp(900.0, 3500.0);
    let mut color = STOPS[7].1;
    for pair in STOPS.windows(2) {
        let ((lo, a), (hi, b)) = (pair[0], pair[1]);
        if t <= hi {
            let f = (t - lo) / (hi - lo);
            color = std::array::from_fn(|i| a[i] + (b[i] - a[i]) * f);
            break;
        }
    }
    let color = color.map(|c| c * scale);
    if color.iter().any(|c| !c.is_finite()) {
        return Err(VolumeError("volume_bad_field"));
    }
    Ok(color)
}

/// A world-space ray with its integration distance in meters.
#[derive(Debug, Clone, Copy)]
pub struct VolumeRay {
    /// Ray origin.
    pub origin: Vec3,
    /// Direction, normalized by the integrator.
    pub direction: Vec3,
    /// Maximum distance along the normalized ray.
    pub limit: f32,
}

/// Single-scattering inputs shared by the CPU mirror and the independent PT reference.
#[derive(Debug, Clone, Copy)]
pub struct VolumeLighting {
    /// Direction from a sample toward the sun, normalized by the integrator.
    pub toward_sun: Vec3,
    /// Direct sun illuminance RGB.
    pub sun_rgb: [f32; 3],
    /// Single-scattering albedo (0..1).
    pub albedo: [f32; 3],
    /// HG asymmetry (-0.99..0.99).
    pub asymmetry: f32,
}

/// Fixed-step single scattering with a shadow march, used to measure the real-time model.
/// The returned `emission` includes emitted and singly scattered radiance. Ambient is excluded
/// so a sun-only comparison against the reference has the same inputs. Invalid lighting gives
/// an emission-only march. This CPU mirror does not approximate the shadow with a coarse grid.
#[must_use]
#[tracing::instrument(skip_all)]
pub fn march_sun(
    field: &SparseVolume,
    ray: VolumeRay,
    quality: VolumeQuality,
    light: VolumeLighting,
) -> VolumeMarch {
    let toward = light.toward_sun.normalize_or_zero();
    if !toward.is_finite()
        || toward == Vec3::ZERO
        || !light.asymmetry.is_finite()
        || light
            .sun_rgb
            .iter()
            .chain(&light.albedo)
            .any(|v| !v.is_finite() || *v < 0.0)
    {
        return march(field, ray.origin, ray.direction, ray.limit, quality);
    }
    let shadow_limit = Vec3::from_array(field.dims.map(|d| d as f32)).length() * field.voxel_size * 2.0;
    integrate(
        field,
        ray.origin,
        ray.direction,
        ray.limit,
        quality,
        |position, v, dir| {
            let shadow = march(field, position, toward, shadow_limit, quality).transmittance;
            let phase = crate::henyey_greenstein(dir.dot(toward), light.asymmetry.clamp(-0.99, 0.99));
            std::array::from_fn(|i| {
                v[i + 1] + v[0] * light.albedo[i].clamp(0.0, 1.0) * light.sun_rgb[i] * phase * shadow
            })
        },
    )
}

/// Linear AOV from the frame shader's sparse ray integrator.
#[derive(Debug, Clone, Copy)]
pub struct VolumeAov {
    /// Unscattered beam transmittance.
    pub transmittance: f32,
    /// Emitted plus singly scattered radiance; no ambient in this validation path.
    pub radiance: [f32; 3],
}

/// Runs the frame shader's exact integrator for a world ray, including the coarse sun shadow.
/// This tool/validation call blocks for its tiny GPU readback; the live frame never calls it.
///
/// # Errors
/// Invalid ray/light, atlas over the device limit, or GPU readback failure.
pub fn trace_ray_aov(
    device: &crate::RenderDevice,
    instance: &SparseVolumeInstance,
    ray: VolumeRay,
    quality: VolumeQuality,
    light: VolumeLighting,
) -> Result<VolumeAov, crate::RenderError> {
    gpu::trace_ray_aov(device, instance, ray, quality, light)
}
