// SPDX-License-Identifier: MPL-2.0
//! Water-entry added-mass slamming impulse (von Karman 1929; Wagner 1932; ADR-17126).
//!
//! As a body enters liquid, its downward-facing patches sweep a growing waterplane area `A_w`
//! with free-surface pile-up (`pi / 2` for small deadrise angles, fading smoothly to `1` for
//! vertical faces). Exact sub-strip centroids and covariances on partially wetted patches give the
//! wetted waterplane dimensions `(L_w, W_w)` and 3D added mass
//! `m_a = (pi / 8) * rho * A_w * W_w / sqrt(1 + (W_w / L_w)^2)`. Positive added-mass growth
//! `Delta m_a` produces an upward slamming impulse at the wetted centroid, capped by a slamming
//! pressure limit and a 6-DOF `f64` inelastic energy limiter so no water entry can add kinetic
//! energy.
//!
//! Determinism: uses `+ − × ÷` and `sqrt` in the step path (zero platform libm); `det_math` is
//! used only in the analytical [`wagner_wedge_peak_force`] helper.

use std::f32::consts::{FRAC_PI_2, PI};

use regia_core::math::det::quat_rotate;
use regia_core::math::{Quat, Vec3};
use regia_detsim::math as det_math;

use super::Kinematics;
use super::fluid::{BodyMassProps, FluidBodyState, FluidSample, SymMat3};
use super::shell::{AeroShell, MAX_PATCHES};

/// Maximum slamming pressure coefficient `p / (0.5 * rho * v^2)` for flat-bottom impacts.
/// High enough to leave wedges at 10°..30° deadrise unclipped while bounding flat-plate slams.
pub const SLAM_PRESSURE_COEFF_MAX: f32 = 80.0;
/// Speed of sound in water, m/s (acoustic water-hammer pressure cap `rho * c * v`).
pub const WATER_SOUND_SPEED: f32 = 1480.0;
/// Wagner (1932) 2D free-surface pile-up factor `pi / 2`.
pub const WAGNER_PILEUP: f32 = FRAC_PI_2;

/// Cosine of deadrise above which full Wagner pile-up (`pi / 2`) applies (~45° deadrise).
const PILEUP_FULL_COS: f32 = 0.70;

/// Output of one step's water-entry slamming evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WaterEntryOutput {
    /// Linear slamming impulse applied to the body, world space, N·s.
    pub linear_impulse: Vec3,
    /// Angular slamming impulse about the center of mass, world space, N·m·s.
    pub angular_impulse: Vec3,
    /// Instantaneous Wagner-wetted waterplane added mass, kg.
    pub wetted_added_mass: f32,
    /// Instantaneous Wagner-wetted projected waterplane area, m².
    pub wetted_area: f32,
    /// Mean slamming pressure over `wetted_area` during this step, pascals (after cap & limiter).
    pub peak_pressure: f32,
}

/// Smooth Hermite step from 0 at `x <= 0` to 1 at `x >= 1`.
fn smooth(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Analytical 2D Wagner (1932) peak slamming force (newtons) at chine wetting for a symmetric
/// wedge of keel `length` (m), `half_beam` (m), and `deadrise_rad` (rad) entering liquid of
/// `density` (kg/m³) vertically at constant `speed` (m/s):
/// `F_peak = (pi^2 / 2) * rho * length * half_beam * speed^2 * cot(deadrise)`.
#[must_use]
pub fn wagner_wedge_peak_force(
    density: f32,
    length: f32,
    half_beam: f32,
    speed: f32,
    deadrise_rad: f32,
) -> f32 {
    let (sin, cos) = det_math::sin_cos(deadrise_rad);
    if sin.abs() <= 1.0e-6 {
        return 0.0;
    }
    0.5 * PI * PI * density * length * half_beam * speed * speed * (cos / sin)
}

/// Computes the 3D waterplane added mass (kg), wetted projected area (m²), body-space wetted
/// centroid, and mean liquid state for downward-facing patches under `pileup_scale`
/// (`0.0` for pure geometric waterline, `WAGNER_PILEUP - 1.0` for Wagner slamming).
///
/// Allocates nothing.
pub(in crate::aero) struct WaterplaneMetrics {
    pub added_mass: f32,
    pub area: f32,
    pub centroid_body: Vec3,
    pub mean_density: f32,
    pub mean_flow_world: Vec3,
    pub mean_up_world: Vec3,
}

impl Default for WaterplaneMetrics {
    fn default() -> Self {
        Self {
            added_mass: 0.0,
            area: 0.0,
            centroid_body: Vec3::ZERO,
            mean_density: 0.0,
            mean_flow_world: Vec3::ZERO,
            mean_up_world: Vec3::Y,
        }
    }
}

/// Measures the wetted waterplane of `shell` for `samples`. When `with_wagner_pileup` is true,
/// the free surface rises around downward-facing penetrating patches by `(pi/2 - 1) * h_pen`
/// (fading smoothly to 0 for steep vertical faces).
pub(in crate::aero) fn measure_waterplane(
    shell: &AeroShell,
    kinematics: &Kinematics,
    center_of_mass: Vec3,
    samples: &[FluidSample],
    with_wagner_pileup: bool,
) -> WaterplaneMetrics {
    let patches = shell.patches();
    let count = patches.len().min(samples.len()).min(MAX_PATCHES);
    if count == 0 {
        return WaterplaneMetrics::default();
    }
    let rotation = kinematics.rotation;
    let to_body = Quat::from_xyzw(-rotation.x, -rotation.y, -rotation.z, rotation.w);

    // Pass 1: per-patch geometric depth and maximum penetration of touching downward faces.
    let mut depths = [0.0_f32; MAX_PATCHES];
    let mut extents = [0.0_f32; MAX_PATCHES];
    let mut sigmas = [0.0_f32; MAX_PATCHES];
    let mut up_bodies = [Vec3::Y; MAX_PATCHES];
    let mut valid = [false; MAX_PATCHES];
    let mut max_penetration = 0.0_f32;

    for i in 0..count {
        let sample = &samples[i];
        if !sample.has_liquid() {
            continue;
        }
        let patch = &patches[i];
        let u_world = sample.unit_normal();
        let u_body = quat_rotate(to_body, u_world);
        let world_pos = kinematics.center_of_mass + quat_rotate(rotation, patch.center - center_of_mass);
        let depth = (sample.surface_height - world_pos.y) * u_world.y;
        let spread = patch.spread_tensor();
        let sigma_sq = spread.quad_form(u_body).max(0.0);
        let extent = (3.0 * sigma_sq).sqrt();

        depths[i] = depth;
        extents[i] = extent;
        sigmas[i] = sigma_sq;
        up_bodies[i] = u_body;
        valid[i] = true;

        let down_cos = -patch.normal.dot(u_body);
        if down_cos > 1.0e-4 && depth + extent > 0.0 {
            max_penetration = max_penetration.max(depth + extent);
        }
    }

    if max_penetration <= 0.0 {
        return WaterplaneMetrics::default();
    }

    // Pass 2: wetted projected area and exact sub-strip wetted centroids on downward-facing patches.
    let mut weights = [0.0_f32; MAX_PATCHES];
    let mut wet_centers = [Vec3::ZERO; MAX_PATCHES];
    let mut wet_shares = [0.0_f32; MAX_PATCHES];

    let mut total_area = 0.0_f32;
    let mut centroid_sum = Vec3::ZERO;
    let mut density_sum = 0.0_f32;
    let mut flow_sum = Vec3::ZERO;
    let mut up_sum = Vec3::ZERO;

    for i in 0..count {
        if !valid[i] {
            continue;
        }
        let patch = &patches[i];
        let u_body = up_bodies[i];
        let down_cos = -patch.normal.dot(u_body);
        if down_cos <= 1.0e-4 {
            continue;
        }
        let pile_lift = if with_wagner_pileup {
            (WAGNER_PILEUP - 1.0) * smooth(down_cos / PILEUP_FULL_COS) * max_penetration
        } else {
            0.0
        };
        let d_eff = depths[i] + pile_lift;
        let e = extents[i];
        let f = if e > 1.0e-6 {
            ((d_eff + e) / (2.0 * e)).clamp(0.0, 1.0)
        } else if d_eff > 0.0 {
            1.0
        } else {
            0.0
        };
        if f <= 0.0 {
            continue;
        }
        let proj_area = (-patch.vector_area_body().dot(u_body)).max(0.0);
        let w = f * proj_area;
        if w <= 0.0 {
            continue;
        }
        let c_wet = if f < 1.0 && sigmas[i] > 1.0e-12 && e > 1.0e-6 {
            let m = patch.spread_tensor().mul_vec(u_body);
            patch.center - m * (3.0 * (1.0 - f) / e)
        } else {
            patch.center
        };

        let sample = &samples[i];
        weights[i] = w;
        wet_centers[i] = c_wet;
        wet_shares[i] = f;
        total_area += w;
        centroid_sum += c_wet * w;
        density_sum += sample.density * w;
        flow_sum += sample.flow_velocity * w;
        up_sum += sample.unit_normal() * w;
    }

    if !(total_area > 1.0e-10 && total_area.is_finite()) {
        return WaterplaneMetrics::default();
    }

    let inv_area = 1.0 / total_area;
    let centroid_body = centroid_sum * inv_area;
    let mean_density = density_sum * inv_area;
    let mean_flow_world = flow_sum * inv_area;
    let mean_up_world = up_sum.normalize_or(Vec3::Y);
    let mean_up_body = quat_rotate(to_body, mean_up_world);

    // Pass 3: exact 3x3 waterplane covariance using parallel-axis theorem on wetted sub-strips.
    let mut cov = SymMat3::ZERO;
    for i in 0..count {
        let w = weights[i];
        if w <= 0.0 {
            continue;
        }
        let patch = &patches[i];
        let mut m_wet = patch.spread_tensor();
        let f = wet_shares[i];
        if f < 1.0 && sigmas[i] > 1.0e-12 {
            let m = m_wet.mul_vec(up_bodies[i]);
            m_wet.add_outer(m, -(1.0 - f * f) / sigmas[i]);
        }
        let r = wet_centers[i] - centroid_body;
        let share = w * inv_area;
        for (dst, src) in cov.0.iter_mut().zip(m_wet.0) {
            *dst += share * src;
        }
        cov.add_outer(r, share);
    }

    // Project covariance onto the 2D plane perpendicular to `mean_up_body`.
    let (t1, t2) = mean_up_body.any_orthonormal_pair();
    let c11 = cov.quad_form(t1).max(0.0);
    let c22 = cov.quad_form(t2).max(0.0);
    let c12 = t1.dot(cov.mul_vec(t2));
    let mid = 0.5 * (c11 + c22);
    let half_diff = 0.5 * (c11 - c22);
    let rad = (half_diff * half_diff + c12 * c12).sqrt();
    let lam_max = (mid + rad).max(0.0);
    let lam_min = (mid - rad).max(0.0);

    let length = (12.0 * lam_max).sqrt();
    let mut width = (12.0 * lam_min).sqrt();
    if length > 1.0e-6 {
        width = width.min(length).min(total_area / length);
    }
    let added_mass = if length > 1.0e-6 && width > 1.0e-6 {
        let ratio = width / length;
        (PI / 8.0) * mean_density * total_area * width / (1.0 + ratio * ratio).sqrt()
    } else {
        0.0
    };

    WaterplaneMetrics {
        added_mass,
        area: total_area,
        centroid_body,
        mean_density,
        mean_flow_world,
        mean_up_world,
    }
}

/// Computes the Wagner / von Karman water-entry added-mass slamming impulse for one fixed step
/// `dt`, updating `state`.
///
/// The impulse is capped by [`SLAM_PRESSURE_COEFF_MAX`] and [`WATER_SOUND_SPEED`] and limited in
/// `f64` by a 6-DOF inelastic energy factor so that water entry never increases kinetic energy in
/// the fluid's rest frame. Allocates nothing.
#[must_use]
pub fn water_entry_impulse(
    shell: &AeroShell,
    kinematics: &Kinematics,
    mass_props: &BodyMassProps,
    dt: f32,
    samples: &[FluidSample],
    state: &mut FluidBodyState,
) -> WaterEntryOutput {
    if !(dt.is_finite() && dt > 0.0) || samples.is_empty() || !mass_props.is_valid() {
        return WaterEntryOutput::default();
    }
    if !(kinematics.center_of_mass.is_finite()
        && kinematics.rotation.is_finite()
        && kinematics.linear_velocity.is_finite()
        && kinematics.angular_velocity.is_finite())
    {
        return WaterEntryOutput::default();
    }

    let wp = measure_waterplane(shell, kinematics, mass_props.center_of_mass, samples, true);
    let delta_ma = state.advance_entry_added_mass(wp.added_mass);
    if delta_ma <= 0.0 || wp.area <= 1.0e-10 {
        return WaterEntryOutput {
            wetted_added_mass: wp.added_mass,
            wetted_area: wp.area,
            ..WaterEntryOutput::default()
        };
    }

    let rotation = kinematics.rotation;
    let to_body = Quat::from_xyzw(-rotation.x, -rotation.y, -rotation.z, rotation.w);
    let arm_body = wp.centroid_body - mass_props.center_of_mass;
    let arm_world = quat_rotate(rotation, arm_body);
    let vel_wet =
        kinematics.linear_velocity + kinematics.angular_velocity.cross(arm_world) - wp.mean_flow_world;
    let v_in = -vel_wet.dot(wp.mean_up_world);
    if !(v_in.is_finite() && v_in > 0.0) {
        return WaterEntryOutput {
            wetted_added_mass: wp.added_mass,
            wetted_area: wp.area,
            ..WaterEntryOutput::default()
        };
    }

    // Raw Wagner added-mass momentum transfer, bounded by the slamming pressure cap.
    let j_raw = delta_ma * v_in;
    let dynamic_cap = SLAM_PRESSURE_COEFF_MAX * 0.5 * wp.mean_density * v_in * v_in;
    let acoustic_cap = wp.mean_density * WATER_SOUND_SPEED * v_in;
    let p_cap = dynamic_cap.min(acoustic_cap);
    let j_cap = p_cap * wp.area * dt;
    let j_mag = j_raw.min(j_cap);
    if !(j_mag.is_finite() && j_mag > 0.0) {
        return WaterEntryOutput {
            wetted_added_mass: wp.added_mass,
            wetted_area: wp.area,
            ..WaterEntryOutput::default()
        };
    }

    let j0 = wp.mean_up_world * j_mag;
    let tau0 = arm_world.cross(j0);

    // Exact 6-DOF inelastic energy limiter in f64: alpha = -a / (-a + 2b) strictly satisfies
    // Delta T = alpha*a + alpha^2*b = a^2*(a - b)/(-a + 2b)^2 < 0 and matches M/(M + dm_a) in 1D.
    let j0_d = j0.as_dvec3();
    let v_rel_d = (kinematics.linear_velocity - wp.mean_flow_world).as_dvec3();
    let tau0_b = quat_rotate(to_body, tau0).as_dvec3();
    let w_b = quat_rotate(to_body, kinematics.angular_velocity).as_dvec3();
    let inv_i = mass_props.inv_inertia_body();
    let inv_i_tau0 = inv_i.mul_dvec3(tau0_b);

    let a = j0_d.dot(v_rel_d) + tau0_b.dot(w_b);
    let b = 0.5 * (j0_d.length_squared() / f64::from(mass_props.mass) + tau0_b.dot(inv_i_tau0));
    if !(a.is_finite() && b.is_finite() && a < 0.0 && b > 0.0) {
        return WaterEntryOutput {
            wetted_added_mass: wp.added_mass,
            wetted_area: wp.area,
            ..WaterEntryOutput::default()
        };
    }
    let alpha = (-a / (-a + 2.0 * b)) as f32;
    let linear_impulse = j0 * alpha;
    let angular_impulse = tau0 * alpha;
    if !(linear_impulse.is_finite() && angular_impulse.is_finite()) {
        return WaterEntryOutput {
            wetted_added_mass: wp.added_mass,
            wetted_area: wp.area,
            ..WaterEntryOutput::default()
        };
    }
    let denom = wp.area * dt;
    let peak_pressure = if denom > 0.0 { (j_mag * alpha) / denom } else { 0.0 };
    WaterEntryOutput {
        linear_impulse,
        angular_impulse,
        wetted_added_mass: wp.added_mass,
        wetted_area: wp.area,
        peak_pressure,
    }
}
