// SPDX-License-Identifier: MPL-2.0
//! Long optical zoom controller with consistent exposure and depth of field (ADR-15937).
//!
//! A [`LensZoom`] component attached alongside [`PhysicalCamera`] (and optionally [`Camera`])
//! drives smooth multi-second focal-length changes (for example a 24 mm to 300 mm zoom over
//! several seconds) while keeping frame exposure consistent and depth of field coupled to the
//! zoom optics:
//!
//! - **Zoom curve ([`ZoomCurve`])**: [`ZoomCurve::Optical`] interpolates focal length
//!   logarithmically (`f_start · exp(u · ln(f_target / f_start))`), giving constant angular
//!   magnification rate per second matching a cinema servo zoom ring. [`ZoomCurve::Linear`]
//!   interpolates linearly in metres.
//! - **Exposure consistency ([`ZoomExposurePolicy`])**: a constant-aperture zoom keeps ISO 2720
//!   EV100 invariant automatically (`EV100 = log2(N² / t) − log2(ISO / 100)`). For variable-aperture
//!   lenses ([`LensZoom::aperture_ramp`]), [`ZoomExposurePolicy::CompensateIso`] solves the exact
//!   ISO needed to hold `EV100` constant across the entire zoom; [`ZoomExposurePolicy::LockManualEv`]
//!   pins [`CameraExposureMode::Manual`].
//! - **Depth-of-field coupling ([`ZoomFocusMode`])**: keeps [`PhysicalCamera::focal_distance`]
//!   safely beyond `focal_length × min_focus_margin` so the thin-lens circle of confusion never
//!   diverges at telephoto lengths, while supporting parfocal hold, synchronized focus rack,
//!   continuous entity tracking, and thin-lens hyperfocal distance (`H = f² / (N · c) + f`).
//!
//! All math uses pinned deterministic functions from `regia_core::math` (`det_exp`, `det_ln`,
//! `det_powf`) so replays produce bit-identical lens parameters across platforms.

use regia_app::prelude::*;
use regia_core::math::{Vec3, det_exp, det_ln, det_powf};
use regia_render::{Camera, CameraExposureMode, DepthOfFieldMode, PhysicalCamera};
use regia_scene::{GlobalTransform, Transform};

use super::CameraSet;

/// Shortest allowed focal length, metres (4 mm fisheye/ultra-wide floor).
pub const MIN_FOCAL_LENGTH_M: f32 = 0.004;
/// Longest allowed focal length, metres (2000 mm super-telephoto ceiling).
pub const MAX_FOCAL_LENGTH_M: f32 = 2.0;
/// Smallest f-number honored during an aperture ramp.
pub const MIN_APERTURE_F_STOPS: f32 = 0.5;
/// Largest f-number honored during an aperture ramp.
pub const MAX_APERTURE_F_STOPS: f32 = 64.0;
/// Lowest ISO auto-compensation writes.
pub const MIN_COMPENSATED_ISO: f32 = 25.0;
/// Highest ISO auto-compensation writes.
pub const MAX_COMPENSATED_ISO: f32 = 204_800.0;
/// Largest focal distance written by focus coupling, metres.
pub const MAX_ZOOM_FOCUS_M: f32 = 10_000.0;

/// How focal length progresses over the eased parameter `u` in `0..=1`.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ZoomCurve {
    /// Logarithmic focal-length interpolation (`f0 · (f1 / f0)^u`): constant angular magnification
    /// rate per unit `u`, matching cinema servo zoom optics.
    #[default]
    Optical,
    /// Linear interpolation in metres (`f0 + (f1 - f0) · u`).
    Linear,
}

impl ZoomCurve {
    /// Wire name (`optical`, `linear`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Optical => "optical",
            Self::Linear => "linear",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "optical" | "log" | "logarithmic" => Some(Self::Optical),
            "linear" => Some(Self::Linear),
            _ => None,
        }
    }
}

/// Easing profile applied to normalized zoom progress `t = elapsed / duration`.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ZoomEasing {
    /// Cubic Hermite `t² (3 − 2t)` (smooth acceleration and deceleration).
    #[default]
    SmoothStep,
    /// Quintic `t³ (t (6t − 15) + 10)` (C2-continuous jerk-free cinema zoom).
    SmootherStep,
    /// Constant speed `t`.
    Linear,
    /// Cubic ease-out `1 − (1 − t)³` (fast initial snap, gentle settle).
    EaseOut,
}

impl ZoomEasing {
    /// Wire name (`smoothstep`, `smootherstep`, `linear`, `ease_out`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::SmoothStep => "smoothstep",
            Self::SmootherStep => "smootherstep",
            Self::Linear => "linear",
            Self::EaseOut => "ease_out",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "smoothstep" => Some(Self::SmoothStep),
            "smootherstep" => Some(Self::SmootherStep),
            "linear" => Some(Self::Linear),
            "ease_out" => Some(Self::EaseOut),
            _ => None,
        }
    }

    /// Evaluates the easing curve for `t` clamped to `0..=1`.
    #[must_use]
    pub fn eval(self, t: f32) -> f32 {
        let t = if t.is_finite() { t.clamp(0.0, 1.0) } else { 0.0 };
        match self {
            Self::SmoothStep => t * t * (3.0 - 2.0 * t),
            Self::SmootherStep => t * t * t * (t * (6.0 * t - 15.0) + 10.0),
            Self::Linear => t,
            Self::EaseOut => {
                let inv = 1.0 - t;
                1.0 - inv * inv * inv
            }
        }
    }
}

/// How [`LensZoom`] couples [`PhysicalCamera::focal_distance`] to the zoom.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq)]
pub enum ZoomFocusMode {
    /// Parfocal zoom lens: holds the camera's current focal distance fixed while keeping it safely
    /// beyond `focal_length × min_focus_margin`.
    #[default]
    Parfocal,
    /// Racks focus distance from `start_m` to `target_m` along the same eased zoom parameter.
    Rack {
        /// Starting focus distance, metres.
        start_m: f32,
        /// Ending focus distance, metres.
        target_m: f32,
    },
    /// Continuously focuses on a world entity (`target`) plus `offset` in world metres so a
    /// moving subject stays sharp while background bokeh deepens during a telephoto zoom.
    TrackTarget {
        /// Entity whose world position is tracked.
        target: Entity,
        /// World-space offset added to the target's position, metres.
        offset: Vec3,
    },
    /// Focuses at the thin-lens hyperfocal distance `H = f² / (N · c) + f` for circle of confusion
    /// `circle_of_confusion_m` (typically `sensor_height / 1000` ≈ 0.000018 m on Super 35).
    Hyperfocal {
        /// Permissible circle of confusion diameter on the sensor, metres.
        circle_of_confusion_m: f32,
    },
}

impl ZoomFocusMode {
    /// Wire name (`parfocal`, `rack`, `track_target`, `hyperfocal`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Parfocal => "parfocal",
            Self::Rack { .. } => "rack",
            Self::TrackTarget { .. } => "track_target",
            Self::Hyperfocal { .. } => "hyperfocal",
        }
    }
}

/// How [`LensZoom`] keeps exposure consistent across focal-length and aperture changes.
#[derive(Reflect, Debug, Clone, Copy, Default, PartialEq)]
pub enum ZoomExposurePolicy {
    /// Leaves the camera's exposure mode and parameters unchanged (a constant-aperture lens in
    /// [`CameraExposureMode::Physical`] or [`CameraExposureMode::Manual`] already keeps EV100
    /// constant as focal length changes).
    #[default]
    Preserve,
    /// Switches to [`CameraExposureMode::Physical`] and adjusts [`PhysicalCamera::iso`] each frame
    /// to keep ISO 2720 `EV100` locked to `target_ev100` (or the camera's initial EV100 when
    /// `None`), even when [`LensZoom::aperture_ramp`] varies the f-number across the zoom.
    CompensateIso {
        /// Explicit EV100 to hold; `None` latches the camera's EV100 at the start of the zoom.
        target_ev100: Option<f32>,
    },
    /// Locks [`PhysicalCamera::exposure`] to [`CameraExposureMode::Manual`] at `ev100`.
    LockManualEv {
        /// Fixed EV100 held across the zoom.
        ev100: f32,
    },
}

impl ZoomExposurePolicy {
    /// Wire name (`preserve`, `compensate_iso`, `lock_manual_ev`).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::CompensateIso { .. } => "compensate_iso",
            Self::LockManualEv { .. } => "lock_manual_ev",
        }
    }
}

/// Snapshot produced by one [`LensZoom::step`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomSample {
    /// Normalized progress `0..=1` before easing.
    pub progress: f32,
    /// Current focal length, metres.
    pub focal_length_m: f32,
    /// Vertical field of view derived from `focal_length_m` and sensor height, radians.
    pub fov_y_rad: f32,
    /// Active f-number after any aperture ramp.
    pub aperture_f_stops: f32,
    /// Active focal distance after focus coupling and safety clamping, metres.
    pub focal_distance_m: f32,
    /// Effective ISO 2720 EV100 of the camera's exposure parameters.
    pub ev100: f32,
    /// `true` while the focal-length ramp is still advancing.
    pub active: bool,
}

/// Evaluates focal length along `curve` between `start_m` and `target_m` at `u` in `0..=1`.
#[must_use]
pub fn interpolate_focal_length(start_m: f32, target_m: f32, u: f32, curve: ZoomCurve) -> f32 {
    let s = sanitize_focal_length(start_m);
    let e = sanitize_focal_length(target_m);
    let u = if u.is_finite() { u.clamp(0.0, 1.0) } else { 0.0 };
    let f = match curve {
        ZoomCurve::Optical => {
            if (s - e).abs() < 1.0e-7 {
                e
            } else {
                s * det_exp(u * det_ln(e / s))
            }
        }
        ZoomCurve::Linear => s + (e - s) * u,
    };
    f.clamp(MIN_FOCAL_LENGTH_M, MAX_FOCAL_LENGTH_M)
}

/// Solves the ISO required so `EV100(aperture, shutter_seconds, iso) == target_ev100`
/// (ISO 2720: `ISO = 100 · (N² / t) / 2^EV100`).
#[must_use]
pub fn iso_for_ev100(aperture_f_stops: f32, shutter_seconds: f32, target_ev100: f32) -> f32 {
    let n = aperture_f_stops.clamp(MIN_APERTURE_F_STOPS, MAX_APERTURE_F_STOPS);
    let t = shutter_seconds.max(1.0e-6);
    if !target_ev100.is_finite() {
        return 100.0;
    }
    let iso = 100.0 * (n * n / t) * det_powf(2.0, -target_ev100);
    if iso.is_finite() {
        iso.clamp(MIN_COMPENSATED_ISO, MAX_COMPENSATED_ISO)
    } else {
        100.0
    }
}

/// Thin-lens hyperfocal distance in metres: `H = f² / (N · c) + f`.
#[must_use]
pub fn hyperfocal_distance_m(focal_length_m: f32, aperture_f_stops: f32, coc_m: f32) -> f32 {
    let f = sanitize_focal_length(focal_length_m);
    let n = aperture_f_stops.clamp(MIN_APERTURE_F_STOPS, MAX_APERTURE_F_STOPS);
    let c = if coc_m.is_finite() && coc_m > 1.0e-7 {
        coc_m
    } else {
        1.8e-5
    };
    ((f * f) / (n * c) + f).clamp(f * 1.2, MAX_ZOOM_FOCUS_M)
}

fn sanitize_focal_length(focal_m: f32) -> f32 {
    if focal_m.is_finite() && focal_m > 0.0 {
        focal_m.clamp(MIN_FOCAL_LENGTH_M, MAX_FOCAL_LENGTH_M)
    } else {
        0.035
    }
}

/// Smooth multi-second optical zoom controller on a camera entity (see module docs).
///
/// # Example
///
/// ```
/// use regia_core::math::Vec3;
/// use regia_framework::camera::zoom::{LensZoom, ZoomCurve, ZoomExposurePolicy};
/// use regia_render::{CameraExposureMode, PhysicalCamera};
///
/// let mut physical = PhysicalCamera {
///     exposure: CameraExposureMode::Physical,
///     aperture_f_stops: 2.8,
///     shutter_seconds: 1.0 / 120.0,
///     iso: 200.0,
///     focal_length: Some(0.024),
///     ..PhysicalCamera::default()
/// };
/// let initial_ev = physical.ev100();
/// let mut zoom = LensZoom::default();
/// zoom.curve = ZoomCurve::Optical;
/// zoom.exposure = ZoomExposurePolicy::CompensateIso { target_ev100: None };
/// zoom.aperture_ramp = Some((2.8, 5.6));
/// assert!(zoom.start(0.024, 0.300, 4.0));
/// let mid = zoom.step(2.0, Vec3::ZERO, None, &mut physical, None);
/// assert!((mid.ev100 - initial_ev).abs() < 1e-3);
/// ```
#[derive(Component, Reflect, Debug, Clone, PartialEq)]
#[reflect(Component, Default)]
pub struct LensZoom {
    /// Focal length when the zoom starts, metres.
    pub start_focal_length_m: f32,
    /// Target focal length when the zoom completes, metres.
    pub target_focal_length_m: f32,
    /// Total duration of the zoom ramp, seconds (`0.0` snaps immediately).
    pub duration_s: f32,
    /// Seconds elapsed in the current zoom ramp.
    pub elapsed_s: f32,
    /// Focal-length progression curve.
    pub curve: ZoomCurve,
    /// Time easing curve.
    pub easing: ZoomEasing,
    /// Depth-of-field focus coupling policy.
    pub focus: ZoomFocusMode,
    /// Exposure consistency policy.
    pub exposure: ZoomExposurePolicy,
    /// Optional variable-aperture ramp `(start_f_stop, target_f_stop)` over the zoom.
    pub aperture_ramp: Option<(f32, f32)>,
    /// Optional depth-of-field kernel to enable while the zoom runs (`None` preserves whatever
    /// [`PhysicalCamera::depth_of_field`] already holds).
    pub dof_mode: Option<DepthOfFieldMode>,
    /// Minimum ratio `focal_distance / focal_length` enforced so thin-lens DoF never divides by
    /// zero at extreme telephoto focal lengths (default `1.2`).
    pub min_focus_margin: f32,
    /// Keep updating [`ZoomFocusMode::TrackTarget`] and [`ZoomFocusMode::Hyperfocal`] even after
    /// the focal-length ramp reaches `duration_s` (default `true`).
    pub hold_tracking: bool,
    /// `true` while the focal-length transition is advancing.
    pub active: bool,
    /// Latched EV100 when [`ZoomExposurePolicy::CompensateIso`] has `target_ev100: None`.
    locked_ev100: Option<f32>,
    /// Last applied focal length, metres.
    current_focal_length_m: f32,
    /// Last applied vertical FOV, radians.
    current_fov_y_rad: f32,
    /// Last effective EV100.
    current_ev100: f32,
}

impl Default for LensZoom {
    fn default() -> Self {
        Self {
            start_focal_length_m: 0.035,
            target_focal_length_m: 0.035,
            duration_s: 0.0,
            elapsed_s: 0.0,
            curve: ZoomCurve::Optical,
            easing: ZoomEasing::SmoothStep,
            focus: ZoomFocusMode::Parfocal,
            exposure: ZoomExposurePolicy::Preserve,
            aperture_ramp: None,
            dof_mode: None,
            min_focus_margin: 1.2,
            hold_tracking: true,
            active: false,
            locked_ev100: None,
            current_focal_length_m: 0.035,
            current_fov_y_rad: 0.0,
            current_ev100: 0.0,
        }
    }
}

impl LensZoom {
    /// Starts a zoom from `from_m` metres to `to_m` metres over `duration_s` seconds.
    ///
    /// Returns `false` if any argument is non-finite, if either focal length is non-positive, or
    /// if `duration_s < 0.0`.
    pub fn start(&mut self, from_m: f32, to_m: f32, duration_s: f32) -> bool {
        if !from_m.is_finite()
            || !to_m.is_finite()
            || !duration_s.is_finite()
            || from_m <= 0.0
            || to_m <= 0.0
            || duration_s < 0.0
        {
            return false;
        }
        self.start_focal_length_m = sanitize_focal_length(from_m);
        self.target_focal_length_m = sanitize_focal_length(to_m);
        self.duration_s = duration_s;
        self.elapsed_s = 0.0;
        self.locked_ev100 = None;
        self.active = true;
        self.current_focal_length_m = self.start_focal_length_m;
        true
    }

    /// Starts a zoom from the current focal length to `to_m` metres over `duration_s` seconds.
    pub fn zoom_to(&mut self, current_focal_m: f32, to_m: f32, duration_s: f32) -> bool {
        self.start(current_focal_m, to_m, duration_s)
    }

    /// Stops any active zoom transition at the current focal length.
    pub fn stop(&mut self) {
        self.active = false;
    }

    /// Current normalized progress in `0..=1`.
    #[must_use]
    pub fn progress(&self) -> f32 {
        if self.duration_s <= 0.0 || !self.duration_s.is_finite() {
            1.0
        } else {
            (self.elapsed_s / self.duration_s).clamp(0.0, 1.0)
        }
    }

    /// Last applied focal length in metres.
    #[must_use]
    pub fn current_focal_length_m(&self) -> f32 {
        self.current_focal_length_m
    }

    /// Last applied vertical FOV in radians.
    #[must_use]
    pub fn current_fov_y_rad(&self) -> f32 {
        self.current_fov_y_rad
    }

    /// Last effective EV100.
    #[must_use]
    pub fn current_ev100(&self) -> f32 {
        self.current_ev100
    }

    /// Advances the zoom by `dt` seconds and updates `physical` (and `camera.fov_y` if present).
    pub fn step(
        &mut self,
        dt: f32,
        camera_pos: Vec3,
        tracked_target_pos: Option<Vec3>,
        physical: &mut PhysicalCamera,
        camera: Option<&mut Camera>,
    ) -> ZoomSample {
        let dt = if dt.is_finite() && dt > 0.0 { dt } else { 0.0 };

        // Latch initial exposure before modifying aperture when compensating ISO.
        if let ZoomExposurePolicy::CompensateIso { target_ev100 } = self.exposure
            && self.locked_ev100.is_none()
        {
            self.locked_ev100 = Some(
                target_ev100
                    .filter(|v| v.is_finite())
                    .unwrap_or_else(|| physical.ev100()),
            );
        }

        let u = if self.active {
            self.elapsed_s += dt;
            let eps = (self.duration_s * 1.0e-5).max(1.0e-6);
            if self.elapsed_s + eps >= self.duration_s {
                self.elapsed_s = self.duration_s.max(0.0);
                self.active = false;
            }
            let raw = self.progress();
            self.easing.eval(raw)
        } else {
            self.easing.eval(self.progress())
        };

        let focal_m = if self.active || self.duration_s == 0.0 || self.elapsed_s > 0.0 {
            interpolate_focal_length(
                self.start_focal_length_m,
                self.target_focal_length_m,
                u,
                self.curve,
            )
        } else {
            sanitize_focal_length(physical.focal_length.unwrap_or(self.start_focal_length_m))
        };

        physical.focal_length = Some(focal_m);
        if let Some(mode) = self.dof_mode {
            physical.depth_of_field = Some(mode);
        }

        if let Some((start_f, end_f)) = self.aperture_ramp
            && start_f.is_finite()
            && end_f.is_finite()
        {
            let a0 = start_f.clamp(MIN_APERTURE_F_STOPS, MAX_APERTURE_F_STOPS);
            let a1 = end_f.clamp(MIN_APERTURE_F_STOPS, MAX_APERTURE_F_STOPS);
            physical.aperture_f_stops = a0 + (a1 - a0) * u;
        }

        match self.exposure {
            ZoomExposurePolicy::Preserve => {}
            ZoomExposurePolicy::CompensateIso { target_ev100 } => {
                let target = target_ev100
                    .filter(|v| v.is_finite())
                    .or(self.locked_ev100)
                    .unwrap_or_else(|| physical.ev100());
                physical.exposure = CameraExposureMode::Physical;
                physical.iso = iso_for_ev100(physical.aperture_f_stops, physical.shutter_seconds, target);
            }
            ZoomExposurePolicy::LockManualEv { ev100 } => {
                if ev100.is_finite() {
                    physical.exposure = CameraExposureMode::Manual { ev100 };
                }
            }
        }

        let margin = if self.min_focus_margin.is_finite() {
            self.min_focus_margin.clamp(1.05, 10.0)
        } else {
            1.2
        };
        let min_focus = (focal_m * margin).max(0.05);
        let desired_focus = match self.focus {
            ZoomFocusMode::Parfocal => physical.focal_distance,
            ZoomFocusMode::Rack { start_m, target_m } => {
                if start_m.is_finite() && target_m.is_finite() {
                    start_m + (target_m - start_m) * u
                } else {
                    physical.focal_distance
                }
            }
            ZoomFocusMode::TrackTarget { offset, .. } => {
                if let Some(target_pos) = tracked_target_pos {
                    let dist = ((target_pos + offset) - camera_pos).length();
                    if dist.is_finite() && dist > 0.0 {
                        dist
                    } else {
                        physical.focal_distance
                    }
                } else {
                    physical.focal_distance
                }
            }
            ZoomFocusMode::Hyperfocal {
                circle_of_confusion_m,
            } => hyperfocal_distance_m(focal_m, physical.aperture_f_stops, circle_of_confusion_m),
        };
        physical.focal_distance = if desired_focus.is_finite() {
            desired_focus.clamp(min_focus, MAX_ZOOM_FOCUS_M)
        } else {
            min_focus
        };

        let fov_y = physical.vertical_fov().unwrap_or(std::f32::consts::FRAC_PI_4);
        if let Some(cam) = camera {
            cam.fov_y = fov_y;
        }

        let ev100 = match physical.exposure {
            CameraExposureMode::Manual { ev100 } => ev100,
            CameraExposureMode::Physical | CameraExposureMode::Inherit => physical.ev100(),
        };

        self.current_focal_length_m = focal_m;
        self.current_fov_y_rad = fov_y;
        self.current_ev100 = ev100;

        ZoomSample {
            progress: self.progress(),
            focal_length_m: focal_m,
            fov_y_rad: fov_y,
            aperture_f_stops: physical.aperture_f_stops,
            focal_distance_m: physical.focal_distance,
            ev100,
            active: self.active,
        }
    }
}

/// Registers [`LensZoom`] types and its `PostUpdate` system (called by [`super::CameraPlugin`]).
pub(super) fn install(app: &mut App) {
    app.register_type::<ZoomCurve>()
        .register_type::<ZoomEasing>()
        .register_type::<ZoomFocusMode>()
        .register_type::<ZoomExposurePolicy>()
        .register_type::<LensZoom>()
        .add_systems(
            PostUpdate,
            step_lens_zooms
                .after(CameraSet::Cinematic)
                .before(CameraSet::Director)
                .before(PostUpdateSet::TransformPropagate),
        );
}

type ZoomCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut LensZoom,
        &'static mut PhysicalCamera,
        Option<&'static mut Camera>,
        Option<&'static Transform>,
    ),
>;

type ZoomTargets<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static Transform>,
        Option<&'static GlobalTransform>,
        Option<&'static ChildOf>,
    ),
    Without<LensZoom>,
>;

fn resolve_live_world_translation(entity: Entity, targets: &ZoomTargets<'_, '_>) -> Option<Vec3> {
    let (local, global, parent) = targets.get(entity).ok()?;
    let Some(local) = local else {
        return global.map(GlobalTransform::translation);
    };
    if parent.is_none() {
        return Some(local.translation);
    }
    let mut affine = local.compute_affine();
    let mut cur_parent = parent.map(ChildOf::parent);
    for _ in 0..64 {
        let Some(p) = cur_parent else {
            break;
        };
        let Ok((p_local, p_global, p_parent)) = targets.get(p) else {
            break;
        };
        if let Some(pl) = p_local {
            affine = pl.compute_affine() * affine;
            cur_parent = p_parent.map(ChildOf::parent);
        } else if let Some(pg) = p_global {
            affine = pg.0 * affine;
            break;
        } else {
            break;
        }
    }
    Some(affine.translation.into())
}

#[tracing::instrument(skip_all, target = "regia_framework", name = "camera_lens_zoom")]
fn step_lens_zooms(time: Res<Time>, mut cameras: ZoomCameras<'_, '_>, targets: ZoomTargets<'_, '_>) {
    let dt = time.delta_secs();
    for (mut zoom, mut physical, mut camera, cam_tf) in &mut cameras {
        let needs_tracking = zoom.hold_tracking
            && matches!(
                zoom.focus,
                ZoomFocusMode::TrackTarget { .. } | ZoomFocusMode::Hyperfocal { .. }
            );
        if !zoom.active && !needs_tracking {
            continue;
        }
        let cam_pos = cam_tf.map_or(Vec3::ZERO, |t| t.translation);
        let tracked_pos = match zoom.focus {
            ZoomFocusMode::TrackTarget { target, .. } => resolve_live_world_translation(target, &targets),
            _ => None,
        };
        zoom.step(dt, cam_pos, tracked_pos, &mut physical, camera.as_deref_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Thin-lens circle of confusion diameter on the sensor, metres.
    fn thin_lens_coc_m(focal_length_m: f32, f_stop: f32, focus_m: f32, object_m: f32) -> f32 {
        let denom = (focus_m - focal_length_m).max(1.0e-5) * object_m.max(1.0e-5);
        (focal_length_m * focal_length_m / f_stop) * (object_m - focus_m).abs() / denom
    }

    #[test]
    fn multi_second_optical_zoom_has_constant_magnification_rate_and_exact_endpoints() {
        let mut physical = PhysicalCamera {
            focal_length: Some(0.024),
            ..PhysicalCamera::default()
        };
        let mut cam = Camera::default();
        let mut zoom = LensZoom {
            curve: ZoomCurve::Optical,
            easing: ZoomEasing::Linear,
            ..LensZoom::default()
        };
        assert!(zoom.start(0.024, 0.384, 4.0)); // 16x zoom -> 2x per second!

        let dt = 1.0 / 60.0;
        let mut focal_per_sec = Vec::new();
        for step in 1..=240 {
            let sample = zoom.step(dt, Vec3::ZERO, None, &mut physical, Some(&mut cam));
            if step % 60 == 0 {
                focal_per_sec.push(sample.focal_length_m);
            }
        }
        assert!(!zoom.active);
        assert!((focal_per_sec[0] - 0.048).abs() < 1e-4, "{focal_per_sec:?}");
        assert!((focal_per_sec[1] - 0.096).abs() < 1e-4, "{focal_per_sec:?}");
        assert!((focal_per_sec[2] - 0.192).abs() < 2e-4, "{focal_per_sec:?}");
        assert!((focal_per_sec[3] - 0.384).abs() < 2e-4, "{focal_per_sec:?}");
        // Camera::fov_y synced to the physical lens at 384 mm.
        let expected_fov = physical.vertical_fov().expect("fov");
        assert!((cam.fov_y - expected_fov).abs() < 1e-6);
    }

    #[test]
    fn variable_aperture_zoom_with_iso_compensation_holds_exposure_constant() {
        let mut physical = PhysicalCamera {
            exposure: CameraExposureMode::Physical,
            aperture_f_stops: 2.8,
            shutter_seconds: 1.0 / 250.0,
            iso: 200.0,
            focal_length: Some(0.024),
            ..PhysicalCamera::default()
        };
        let baseline_ev = physical.ev100();
        let mut zoom = LensZoom {
            curve: ZoomCurve::Optical,
            easing: ZoomEasing::SmootherStep,
            exposure: ZoomExposurePolicy::CompensateIso { target_ev100: None },
            aperture_ramp: Some((2.8, 5.6)),
            ..LensZoom::default()
        };
        assert!(zoom.start(0.024, 0.300, 3.0));

        let mut max_ev_drift = 0.0f32;
        for _ in 0..180 {
            let sample = zoom.step(1.0 / 60.0, Vec3::ZERO, None, &mut physical, None);
            let drift = (sample.ev100 - baseline_ev).abs();
            max_ev_drift = max_ev_drift.max(drift);
            assert!((physical.ev100() - baseline_ev).abs() < 1e-3);
        }
        assert!(
            max_ev_drift < 1e-3,
            "EV100 drifted by {max_ev_drift} across variable-aperture 24->300mm zoom"
        );
        // f/2.8 -> f/5.6 is 2 stops darker aperture, so ISO must rise 4x (200 -> 800).
        assert!(
            (physical.iso - 800.0).abs() < 1.0,
            "expected ISO ~800, got {}",
            physical.iso
        );
    }

    #[test]
    fn tracked_focus_and_dof_coc_stay_consistent_across_long_zoom() {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, crate::camera::CameraPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
                1.0 / 60.0,
            )));
        let pod = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 0.0, -40.0)),
                GlobalTransform(Transform::from_translation(Vec3::new(0.0, 0.0, -40.0)).compute_affine()),
            ))
            .id();
        let mut zoom = LensZoom {
            curve: ZoomCurve::Optical,
            easing: ZoomEasing::SmoothStep,
            focus: ZoomFocusMode::TrackTarget {
                target: pod,
                offset: Vec3::ZERO,
            },
            dof_mode: Some(DepthOfFieldMode::Bokeh),
            ..LensZoom::default()
        };
        assert!(zoom.start(0.024, 0.300, 2.0));
        let cam = app
            .world_mut()
            .spawn((
                Transform::IDENTITY,
                Camera::default(),
                PhysicalCamera {
                    aperture_f_stops: 2.8,
                    focal_length: Some(0.024),
                    focal_distance: 40.0,
                    ..PhysicalCamera::default()
                },
                zoom,
            ))
            .id();

        let mut first_coc = 0.0f32;
        let mut prev_fixed_coc = 0.0f32;
        let mut last_tracked_coc = 0.0f32;
        let mut prev_focal_m = 0.0f32;
        // Frame 0 on MinimalPlugins + ManualDuration runs with dt = 0, so 121 updates advance
        // exactly 120 * (1/60 s) = 2.0 s across the full 24 mm -> 300 mm zoom.
        for step in 0..=120 {
            // Target moves away from 40 m to 52 m during the zoom.
            let z = -(40.0 + step as f32 * 0.1);
            let tf = Transform::from_translation(Vec3::new(0.0, 0.0, z));
            *app.world_mut().get_mut::<Transform>(pod).expect("pod tf") = tf;
            app.update();
            let phys = *app.world().get::<PhysicalCamera>(cam).expect("phys");
            let focal_m = phys.focal_length.expect("f");
            assert!(
                focal_m >= prev_focal_m - 1e-6,
                "step {step}: focal length dropped {prev_focal_m} -> {focal_m}"
            );
            prev_focal_m = focal_m;
            assert!(
                (phys.focal_distance - (-z)).abs() < 1e-3,
                "step {step}: focus {} vs pod {}",
                phys.focal_distance,
                -z
            );
            // At a fixed subject distance (40 m), optical CoC of a 200 m background grows
            // monotonically as focal length climbs from 24 mm to 300 mm; meanwhile the tracked
            // subject itself stays at exact zero CoC on the focal plane.
            let fixed_coc = thin_lens_coc_m(focal_m, phys.aperture_f_stops, 40.0, 200.0);
            assert!(
                fixed_coc >= prev_fixed_coc - 1e-6,
                "step {step}: fixed-focus CoC dropped {prev_fixed_coc} -> {fixed_coc}"
            );
            prev_fixed_coc = fixed_coc;

            let tracked_coc = thin_lens_coc_m(focal_m, phys.aperture_f_stops, phys.focal_distance, 200.0);
            if step == 0 {
                first_coc = tracked_coc;
            }
            last_tracked_coc = tracked_coc;
        }
        // At 300 mm, f/2.8, focused at 52 m, a 200 m background has CoC = 0.460 mm (~112x the
        // 24 mm CoC and ~25x a 0.018 mm sensor-sharpness threshold).
        let expected_end_coc = thin_lens_coc_m(0.300, 2.8, 52.0, 200.0);
        assert!(
            (last_tracked_coc - expected_end_coc).abs() < 1.0e-5,
            "end CoC {last_tracked_coc} should match analytical thin-lens CoC {expected_end_coc}"
        );
        assert!(
            last_tracked_coc > first_coc * 100.0,
            "300 mm telephoto should increase background bokeh >100x over 24 mm: start={first_coc}, end={last_tracked_coc}"
        );
    }

    #[test]
    fn zoom_is_bit_deterministic_across_runs() {
        let run = || {
            let mut phys = PhysicalCamera {
                exposure: CameraExposureMode::Physical,
                aperture_f_stops: 2.0,
                shutter_seconds: 1.0 / 120.0,
                iso: 100.0,
                ..PhysicalCamera::default()
            };
            let mut zoom = LensZoom {
                exposure: ZoomExposurePolicy::CompensateIso { target_ev100: None },
                aperture_ramp: Some((2.0, 4.0)),
                focus: ZoomFocusMode::Hyperfocal {
                    circle_of_confusion_m: 0.000_018,
                },
                ..LensZoom::default()
            };
            zoom.start(0.020, 0.400, 3.0);
            let mut out = Vec::new();
            for _ in 0..180 {
                let s = zoom.step(1.0 / 60.0, Vec3::ZERO, None, &mut phys, None);
                out.push((
                    s.focal_length_m.to_bits(),
                    s.fov_y_rad.to_bits(),
                    s.focal_distance_m.to_bits(),
                    s.ev100.to_bits(),
                    phys.iso.to_bits(),
                ));
            }
            out
        };
        assert_eq!(run(), run());
    }
}
