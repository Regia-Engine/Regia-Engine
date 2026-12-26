// SPDX-License-Identifier: Apache-2.0
// Ported from ArthurBrussee/brush @ d43bd1e6b232c4d85112bdf7ad1c317b3973915e (Apache-2.0),
// crates/brush-render/src/kernels/{sh,helpers,project_visible,rasterize}.rs.
// Source: https://github.com/ArthurBrussee/brush
// Copyright Brush contributors. Licensed under the Apache License, Version 2.0.
// See licenses/brush-LICENSE. Modified for homogeneous projection and opaque depth.
//! CPU reference for the forward splat kernels.
use regia_asset::gaussian_splats::{GaussianSplat, SplatAsset, SplatError};
use regia_core::math::{Mat3, Mat4, Quat, Vec3, Vec4};

/// Camera inputs shared by GPU rendering and the CPU reference.
#[derive(Debug, Clone, Copy)]
pub struct SplatView {
    /// World to clip transform, right handed, depth in 0..1 (near to far).
    pub view_projection: Mat4,
    /// World-space eye for view-dependent color.
    pub eye: Vec3,
    /// Width and height in pixels.
    pub size: [u32; 2],
    /// Linear HDR multiplier applied to splat radiance before compositing.
    pub pre_exposure: f32,
}
impl SplatView {
    /// Creates an unexposed view.
    #[must_use]
    pub fn new(view_projection: Mat4, eye: Vec3, size: [u32; 2]) -> Self {
        Self {
            view_projection,
            eye,
            size,
            pre_exposure: 1.0,
        }
    }
    pub(crate) fn valid(&self) -> bool {
        self.view_projection.is_finite()
            && self.eye.is_finite()
            && !self.size.contains(&0)
            && self.size.iter().all(|&v| v <= 8192)
            && self.pre_exposure.is_finite()
            && (0.0..=1.0e6).contains(&self.pre_exposure)
    }
}
/// One projected ellipse, independent of any GPU buffer layout.
#[derive(Debug, Clone, Copy)]
pub struct ProjectedSplat {
    /// Pixel center (top-left origin).
    pub center: [f32; 2],
    /// Normalized device depth, smaller is nearer.
    pub depth: f32,
    /// Inverse covariance, xx/xy/yy.
    pub conic: [f32; 3],
    /// Nonnegative linear RGB.
    pub color: [f32; 3],
    /// Peak alpha.
    pub opacity: f32,
    /// Half extents at the alpha cutoff.
    pub extent: [f32; 2],
}

/// Evaluates real SH through degree three; adds the 3DGS 0.5 offset and clamps below zero.
/// `direction` is normalized internally; squared length at most 1e-12 uses +Z.
#[must_use]
pub fn sh_color(sh: &[[f32; 3]; 16], degree: u32, direction: Vec3) -> [f32; 3] {
    let v = if direction.length_squared() > 1.0e-12 {
        (direction / direction.abs().max_element())
            .try_normalize()
            .unwrap_or(Vec3::Z)
    } else {
        Vec3::Z
    };
    let (x, y, z) = (v.x, v.y, v.z);
    let fc1 = x * x - y * y;
    let fs1 = 2.0 * x * y;
    let f0b = -1.092_548_5 * z;
    let f0c = -2.285_229 * z * z + 0.457_045_8;
    let f1b = 1.445_305_7 * z;
    let basis = [
        0.282_094_8,
        -0.488_602_5 * y,
        0.488_602_5 * z,
        -0.488_602_5 * x,
        0.546_274_24 * fs1,
        f0b * y,
        0.946_174_7 * z * z - 0.315_391_57,
        f0b * x,
        0.546_274_24 * fc1,
        -0.590_043_6 * (x * fs1 + y * fc1),
        f1b * fs1,
        f0c * y,
        z * (1.865_881_7 * z * z - 1.119_529),
        f0c * x,
        f1b * fc1,
        -0.590_043_6 * (x * fc1 - y * fs1),
    ];
    let mut color = Vec3::splat(0.5);
    for (coeff, weight) in sh.iter().zip(basis).take(((degree.min(3) + 1).pow(2)) as usize) {
        color += Vec3::from_array(*coeff) * weight;
    }
    color.max(Vec3::ZERO).to_array()
}

/// Projects an oriented Gaussian by J R S (J R S)ᵀ and a 0.3-pixel variance floor.
/// Returns `None` behind the camera, outside depth range, or below the alpha cutoff.
#[must_use]
pub fn project(splat: &GaussianSplat, degree: u32, view: &SplatView) -> Option<ProjectedSplat> {
    if !view.valid() || splat.opacity < 1.0 / 255.0 {
        return None;
    }
    let m = view.view_projection;
    let p = Vec3::from_array(splat.position);
    let c = m * p.extend(1.0);
    if c.w <= 1.0e-6 || !c.is_finite() {
        return None;
    }
    let ndc = c.truncate() / c.w;
    if !(0.0..=1.0).contains(&ndc.z) {
        return None;
    }
    let dx = (m.row(0).truncate() - m.row(3).truncate() * ndc.x) * (view.size[0] as f32 * 0.5 / c.w);
    let dy = (m.row(1).truncate() - m.row(3).truncate() * ndc.y) * (-0.5 * view.size[1] as f32 / c.w);
    let rs = Mat3::from_quat(Quat::from_array(splat.rotation))
        * Mat3::from_diagonal(Vec3::from_array(splat.scale));
    let a = rs.transpose() * dx;
    let b = rs.transpose() * dy;
    let xx = a.dot(a) + 0.3;
    let xy = a.dot(b);
    let yy = b.dot(b) + 0.3;
    let det = xx * yy - xy * xy;
    if !det.is_finite() || det <= 0.0 {
        return None;
    }
    let power = (255.0 * splat.opacity).ln();
    let extent = [(2.0 * power * xx).sqrt(), (2.0 * power * yy).sqrt()];
    let center = [
        (ndc.x * 0.5 + 0.5) * view.size[0] as f32,
        (0.5 - ndc.y * 0.5) * view.size[1] as f32,
    ];
    if center[0] + extent[0] < 0.0
        || center[1] + extent[1] < 0.0
        || center[0] - extent[0] > view.size[0] as f32
        || center[1] - extent[1] > view.size[1] as f32
    {
        return None;
    }
    Some(ProjectedSplat {
        center,
        depth: ndc.z,
        conic: [yy / det, -xy / det, xx / det],
        color: sh_color(&splat.sh, degree, p - view.eye).map(|c| c * view.pre_exposure),
        opacity: splat.opacity,
        extent,
    })
}

/// Independent CPU front-to-back reference over an opaque linear HDR plate.
///
/// # Errors
/// `splat_bad_view` or `splat_length` for invalid inputs.
#[tracing::instrument(skip_all)]
pub fn render_reference(
    asset: &SplatAsset,
    view: &SplatView,
    depth: &[f32],
    background: &[[f32; 4]],
) -> Result<Vec<[f32; 4]>, SplatError> {
    if !view.valid() {
        return Err(SplatError("splat_bad_view"));
    }
    let size = view.size[0] as usize * view.size[1] as usize;
    if depth.len() != size || background.len() != size {
        return Err(SplatError("splat_length"));
    }
    let mut projected: Vec<_> = asset
        .splats()
        .iter()
        .filter_map(|s| project(s, asset.degree(), view))
        .collect();
    projected.sort_by(|a, b| a.depth.total_cmp(&b.depth));
    let mut out = background.to_vec();
    for (i, pixel) in out.iter_mut().enumerate() {
        let x = (i % view.size[0] as usize) as f32 + 0.5;
        let y = (i / view.size[0] as usize) as f32 + 0.5;
        let mut transmittance = 1.0;
        let mut color = Vec3::ZERO;
        for s in &projected {
            if s.depth > depth[i] {
                continue;
            }
            let dx = x - s.center[0];
            let dy = y - s.center[1];
            let sigma = 0.5 * (s.conic[0] * dx * dx + s.conic[2] * dy * dy) + s.conic[1] * dx * dy;
            let alpha = (s.opacity * (-sigma).exp()).min(0.999);
            if sigma < 0.0 || alpha < 1.0 / 255.0 {
                continue;
            }
            let next = transmittance * (1.0 - alpha);
            if next <= 1.0e-4 {
                break;
            }
            color += Vec3::from_array(s.color) * (alpha * transmittance);
            transmittance = next;
        }
        let bg = Vec4::from_array(*pixel);
        *pixel = (color + bg.truncate() * transmittance)
            .extend(1.0 - transmittance + bg.w * transmittance)
            .to_array();
    }
    Ok(out)
}
