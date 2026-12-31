// SPDX-License-Identifier: MPL-2.0
//! Aim-down-sights (ADS) sight-socket alignment, FOV blending, and feel scaling (ADR-16614).

use std::f32::consts::PI;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3, det_nlerp};
use regia_scene::Transform;
use serde::{Deserialize, Serialize};

/// Parameters controlling aim-down-sights transition, FOVs, and feel multipliers.
#[derive(Reflect, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct AdsParams {
    /// Time in seconds to blend from hip (`0`) to full ADS (`1`).
    pub ads_in_secs: f32,
    /// Time in seconds to blend from full ADS (`1`) back to hip (`0`).
    pub ads_out_secs: f32,
    /// World camera vertical FOV at hip (radians).
    pub hip_world_fov_y: f32,
    /// World camera vertical FOV at full ADS (radians).
    pub ads_world_fov_y: f32,
    /// View-model overlay vertical FOV at hip (radians).
    pub hip_view_model_fov_y: f32,
    /// View-model overlay vertical FOV at full ADS (radians).
    pub ads_view_model_fov_y: f32,
    /// Weapon sway multiplier at full ADS (`0..=1`).
    pub sway_scale: f32,
    /// Recoil kick multiplier at full ADS (`0..=1`).
    pub recoil_scale: f32,
    /// Look sensitivity multiplier at full ADS (`> 0`).
    pub sensitivity_scale: f32,
}

impl Default for AdsParams {
    fn default() -> Self {
        Self {
            ads_in_secs: 0.18,
            ads_out_secs: 0.15,
            hip_world_fov_y: 75.0_f32.to_radians(),
            ads_world_fov_y: 50.0_f32.to_radians(),
            hip_view_model_fov_y: 60.0_f32.to_radians(),
            ads_view_model_fov_y: 42.0_f32.to_radians(),
            sway_scale: 0.25,
            recoil_scale: 0.65,
            sensitivity_scale: 0.55,
        }
    }
}

impl AdsParams {
    /// Return a sanitized copy with finite, in-range values.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let d = Self::default();
        let pick = |v: f32, fallback: f32, lo: f32, hi: f32| {
            if v.is_finite() { v.clamp(lo, hi) } else { fallback }
        };
        let min_fov = 0.05;
        let max_fov = PI - 0.05;
        Self {
            ads_in_secs: pick(self.ads_in_secs, d.ads_in_secs, 0.0, 10.0),
            ads_out_secs: pick(self.ads_out_secs, d.ads_out_secs, 0.0, 10.0),
            hip_world_fov_y: pick(self.hip_world_fov_y, d.hip_world_fov_y, min_fov, max_fov),
            ads_world_fov_y: pick(self.ads_world_fov_y, d.ads_world_fov_y, min_fov, max_fov),
            hip_view_model_fov_y: pick(
                self.hip_view_model_fov_y,
                d.hip_view_model_fov_y,
                min_fov,
                max_fov,
            ),
            ads_view_model_fov_y: pick(
                self.ads_view_model_fov_y,
                d.ads_view_model_fov_y,
                min_fov,
                max_fov,
            ),
            sway_scale: pick(self.sway_scale, d.sway_scale, 0.0, 2.0),
            recoil_scale: pick(self.recoil_scale, d.recoil_scale, 0.0, 2.0),
            sensitivity_scale: pick(self.sensitivity_scale, d.sensitivity_scale, 0.05, 4.0),
        }
    }
}

/// Hermite smoothstep `3 t^2 - 2 t^3`, clamped to `[0, 1]`.
#[must_use]
pub fn smoothstep(t: f32) -> f32 {
    let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
    t * t * (3.0 - 2.0 * t)
}

/// Compute the camera-space weapon transform that places `sight_socket` (weapon-local) at
/// `(0, 0, -eye_relief_m)` looking straight down the camera's `-Z` axis (`Quat::IDENTITY`).
///
/// Exact rigid-transform inversion: `T_ads * T_sight = Translate(0, 0, -eye_relief_m)`, so
/// `R_ads = R_sight^-1` and `p_ads = (0, 0, -eye_relief_m) - R_ads * p_sight`.
#[must_use]
pub fn ads_align_weapon_pose(sight_socket: Transform, eye_relief_m: f32) -> Transform {
    let eye_relief = if eye_relief_m.is_finite() && eye_relief_m > 0.01 {
        eye_relief_m
    } else {
        0.20
    };
    let sight_rot = if sight_socket.rotation.is_finite() && sight_socket.rotation.length_squared() > 1e-8 {
        sight_socket.rotation.normalize()
    } else {
        Quat::IDENTITY
    };
    let sight_pos = if sight_socket.translation.is_finite() {
        sight_socket.translation
    } else {
        Vec3::ZERO
    };
    let ads_rot = sight_rot.inverse().normalize();
    let ads_pos = Vec3::new(0.0, 0.0, -eye_relief) - (ads_rot * sight_pos);
    Transform {
        translation: ads_pos,
        rotation: ads_rot,
        scale: Vec3::ONE,
    }
}

/// Running ADS blend state and derived multipliers for the current frame.
#[derive(Reflect, Clone, Copy, Debug, PartialEq)]
pub struct AdsState {
    /// Linear blend progress in `[0, 1]`.
    pub raw_alpha: f32,
    /// Smoothed blend factor in `[0, 1]` (`smoothstep(raw_alpha)`).
    pub alpha: f32,
    /// Blended sway multiplier for this frame.
    pub sway_scale: f32,
    /// Blended recoil multiplier for this frame.
    pub recoil_scale: f32,
    /// Blended look sensitivity multiplier for this frame.
    pub sensitivity_scale: f32,
    /// Blended world camera vertical FOV (radians).
    pub world_fov_y: f32,
    /// Blended view-model vertical FOV (radians).
    pub view_model_fov_y: f32,
}

impl Default for AdsState {
    fn default() -> Self {
        let p = AdsParams::default();
        Self {
            raw_alpha: 0.0,
            alpha: 0.0,
            sway_scale: 1.0,
            recoil_scale: 1.0,
            sensitivity_scale: 1.0,
            world_fov_y: p.hip_world_fov_y,
            view_model_fov_y: p.hip_view_model_fov_y,
        }
    }
}

impl AdsState {
    /// Advance the ADS blend toward `aiming` over `dt` seconds and recompute derived scales/FOVs.
    pub fn step(&mut self, params: &AdsParams, aiming: bool, dt: f32) -> f32 {
        let p = params.sanitized();
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };
        if !self.raw_alpha.is_finite() {
            self.raw_alpha = 0.0;
        }
        if aiming {
            let delta = if p.ads_in_secs > 1e-5 {
                dt / p.ads_in_secs
            } else {
                1.0
            };
            self.raw_alpha = (self.raw_alpha + delta).clamp(0.0, 1.0);
        } else {
            let delta = if p.ads_out_secs > 1e-5 {
                dt / p.ads_out_secs
            } else {
                1.0
            };
            self.raw_alpha = (self.raw_alpha - delta).clamp(0.0, 1.0);
        }
        let a = smoothstep(self.raw_alpha);
        self.alpha = a;
        self.sway_scale = 1.0 + (p.sway_scale - 1.0) * a;
        self.recoil_scale = 1.0 + (p.recoil_scale - 1.0) * a;
        self.sensitivity_scale = 1.0 + (p.sensitivity_scale - 1.0) * a;
        self.world_fov_y = p.hip_world_fov_y + (p.ads_world_fov_y - p.hip_world_fov_y) * a;
        self.view_model_fov_y =
            p.hip_view_model_fov_y + (p.ads_view_model_fov_y - p.hip_view_model_fov_y) * a;
        self.alpha
    }

    /// Interpolate between `hip_pose` and the aligned ADS pose at the current [`Self::alpha`].
    #[must_use]
    pub fn weapon_pose(&self, hip_pose: Transform, sight_socket: Transform, eye_relief_m: f32) -> Transform {
        let ads_pose = ads_align_weapon_pose(sight_socket, eye_relief_m);
        let hip_rot = if hip_pose.rotation.is_finite() && hip_pose.rotation.length_squared() > 1e-8 {
            hip_pose.rotation.normalize()
        } else {
            Quat::IDENTITY
        };
        let hip_pos = if hip_pose.translation.is_finite() {
            hip_pose.translation
        } else {
            Vec3::ZERO
        };
        let scale = if hip_pose.scale.is_finite() {
            hip_pose.scale
        } else {
            Vec3::ONE
        };
        Transform {
            translation: hip_pos.lerp(ads_pose.translation, self.alpha),
            rotation: det_nlerp(hip_rot, ads_pose.rotation, self.alpha),
            scale,
        }
    }
}
