// SPDX-License-Identifier: MPL-2.0
//! Very bright far flash with range-fitted HDR rendering, bloom excitation and asymmetric
//! auto-exposure response (`ADR-15935`).
//!
//! A flash kilometres away often lies beyond `camera.far`, and raw emissive values can overflow
//! `Rgba16Float` (65504) into `+inf`, which post-processing clamps to black. [`FarFlashes`]
//! projects each active flash onto a range-fitted proxy inside `0.85 * camera.far` preserving its
//! exact angular diameter, emits a finite HDR core plus an atmospheric forward-scatter veil that
//! feeds both multi-mip bloom and the GPU luminance histogram, and updates [`FarFlashExposure`]
//! with a fast-attack / slow-recovery stop-down response.

use regia_app::prelude::*;
use regia_core::math::{Vec3, det_exp_f64, det_tan};

use crate::format::{
    BlendMode, ColorKey, EmitterDef, InitModule, RangeDef, RenderMode, RenderModule, ShapeDef, SpawnMode,
    SpawnModule, SpriteId, SystemModule, UpdateModule, VFX_FORMAT_VERSION, VelocityDef, VfxSystemDef,
};
use crate::gpu::VfxCamera;
use crate::plugin::VfxView;
use crate::scene::VfxScene;
use crate::sim::SpawnJob;

/// Internal library system name registered on first flash trigger.
const FAR_FLASH_SYSTEM: &str = "__regia_far_flash";
/// Fraction of `camera.far` at which distant flashes beyond the far plane are range-fitted.
const RANGE_FIT_FRACTION: f32 = 0.85;
/// Maximum display-referred linear radiance written by a flash core (safe under `Rgba16Float`
/// after post-exposure and white-balance multipliers).
pub const MAX_FAR_FLASH_RADIANCE: f32 = 12_000.0;

/// Configuration for a distant, very bright HDR flash.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FarFlashSpec {
    /// World-space flash position (may be tens of kilometres away, past `camera.far`).
    pub position: Vec3,
    /// Physical radius of the bright core in metres (preserved angularly when range-fitted).
    pub physical_radius_m: f32,
    /// Peak display-referred linear HDR radiance of the flash core (e.g. `500..=12000`).
    pub peak_radiance: f32,
    /// Angular radius of the atmospheric forward-scatter / veiling-glare halo in degrees.
    pub angular_veil_deg: f32,
    /// Ratio of atmospheric veil radiance to core radiance (`0..=0.25`).
    pub veil_strength: f32,
    /// Rise time to peak brightness in seconds.
    pub rise_s: f32,
    /// Hold duration at peak brightness in seconds.
    pub hold_s: f32,
    /// Decay duration from peak back to zero in seconds.
    pub decay_s: f32,
    /// Linear RGB chromaticity of the flash (normalized by peak channel if needed).
    pub color: [f32; 3],
    /// Maximum camera exposure stop-down in EV induced by this flash (`0..=8`).
    pub max_stop_down_ev: f32,
    /// Fast adaptation time constant on flash onset (seconds).
    pub attack_s: f32,
    /// Smooth recovery time constant after the flash decays (seconds).
    pub release_s: f32,
    /// Deterministic seed.
    pub seed: u64,
}

impl Default for FarFlashSpec {
    fn default() -> Self {
        Self {
            position: Vec3::new(0.0, 2_000.0, -10_000.0),
            physical_radius_m: 220.0,
            peak_radiance: 3_000.0,
            angular_veil_deg: 22.0,
            veil_strength: 0.00025,
            rise_s: 0.02,
            hold_s: 0.08,
            decay_s: 0.25,
            color: [1.0, 0.97, 0.91],
            max_stop_down_ev: 3.5,
            attack_s: 0.035,
            release_s: 0.55,
            seed: 1,
        }
    }
}

impl FarFlashSpec {
    /// Total duration of the flash envelope in seconds (`rise_s + hold_s + decay_s`).
    #[must_use]
    pub fn total_duration_s(&self) -> f32 {
        let rise = sanitize_nonneg(self.rise_s);
        let hold = sanitize_nonneg(self.hold_s);
        let decay = sanitize_nonneg(self.decay_s).max(0.01);
        rise + hold + decay
    }

    /// Evaluates the deterministic flash brightness envelope in `[0, 1]` at `elapsed_s`.
    #[must_use]
    pub fn envelope(&self, elapsed_s: f32) -> f32 {
        if !elapsed_s.is_finite() || elapsed_s < 0.0 {
            return 0.0;
        }
        let rise = sanitize_nonneg(self.rise_s);
        let hold = sanitize_nonneg(self.hold_s);
        let decay = sanitize_nonneg(self.decay_s).max(0.01);
        if elapsed_s < rise {
            let u = (elapsed_s / rise).clamp(0.0, 1.0);
            u * u * (3.0 - 2.0 * u)
        } else if elapsed_s <= rise + hold {
            1.0
        } else {
            let d = elapsed_s - rise - hold;
            if d >= decay {
                return 0.0;
            }
            let u = (d / decay).clamp(0.0, 1.0);
            let rem = 1.0 - u;
            rem * rem
        }
    }
}

fn sanitize_nonneg(v: f32) -> f32 {
    if v.is_finite() { v.max(0.0) } else { 0.0 }
}

/// Camera exposure stop-down state produced by active [`FarFlashes`].
///
/// Hosts that drive `PostSettings::exposure_compensation` can subtract [`Self::stop_down_ev`]
/// to pair fast iris/sensor glare response with the GPU histogram auto-exposure pass.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq)]
pub struct FarFlashExposure {
    stop_down_ev: f32,
    target_ev: f32,
}

impl FarFlashExposure {
    /// Current positive EV stop-down (`0.0` at rest; positive means stop exposure down / darker).
    #[must_use]
    pub fn stop_down_ev(&self) -> f32 {
        self.stop_down_ev
    }

    /// Instantaneous target stop-down EV before asymmetric smoothing.
    #[must_use]
    pub fn target_ev(&self) -> f32 {
        self.target_ev
    }

    /// Linear exposure multiplier corresponding to [`Self::stop_down_ev`] (`2^-ev`, in `(0, 1]`).
    #[must_use]
    pub fn linear_multiplier(&self) -> f32 {
        (-self.stop_down_ev.max(0.0)).exp2()
    }

    /// Resets adaptation state to neutral (`0.0` EV).
    pub fn reset(&mut self) {
        self.stop_down_ev = 0.0;
        self.target_ev = 0.0;
    }

    fn update(&mut self, target_ev: f32, attack_s: f32, release_s: f32, dt: f32) {
        let target = if target_ev.is_finite() {
            target_ev.clamp(0.0, 8.0)
        } else {
            0.0
        };
        self.target_ev = target;
        if !dt.is_finite() || dt <= 0.0 {
            return;
        }
        let tau = if target > self.stop_down_ev {
            attack_s.clamp(0.005, 2.0)
        } else {
            release_s.clamp(0.02, 10.0)
        };
        let alpha = (1.0 - det_exp_f64(-f64::from(dt) / f64::from(tau))) as f32;
        self.stop_down_ev += (target - self.stop_down_ev) * alpha.clamp(0.0, 1.0);
        if self.stop_down_ev < 1e-4 && target == 0.0 {
            self.stop_down_ev = 0.0;
        }
    }
}

/// Snapshot of one active far flash for inspection and agent reporting.
#[derive(Debug, Clone, PartialEq)]
pub struct FarFlashSnapshot {
    /// Unique flash id.
    pub id: u64,
    /// World-space position of the flash.
    pub position: Vec3,
    /// Elapsed time since trigger in seconds.
    pub elapsed_s: f32,
    /// Total flash duration in seconds.
    pub duration_s: f32,
    /// Current brightness envelope in `[0, 1]`.
    pub envelope: f32,
    /// Current display-referred core radiance.
    pub current_radiance: f32,
}

#[derive(Debug, Clone)]
struct ActiveFlash {
    id: u64,
    spec: FarFlashSpec,
    elapsed_s: f32,
    instance_id: Option<u64>,
}

/// Active distant flashes and their shared proxy rendering state.
#[derive(Resource, Debug, Default)]
pub struct FarFlashes {
    next_id: u64,
    flashes: Vec<ActiveFlash>,
}

impl FarFlashes {
    /// Triggers a new far flash and returns its id.
    pub fn trigger(&mut self, spec: FarFlashSpec) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.flashes.push(ActiveFlash {
            id,
            spec,
            elapsed_s: 0.0,
            instance_id: None,
        });
        id
    }

    /// Number of currently active flashes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.flashes.len()
    }

    /// True when no flash is active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.flashes.is_empty()
    }

    /// Snapshots of all currently active flashes.
    #[must_use]
    pub fn snapshots(&self) -> Vec<FarFlashSnapshot> {
        self.flashes
            .iter()
            .map(|f| {
                let env = f.spec.envelope(f.elapsed_s);
                let peak = sanitize_nonneg(f.spec.peak_radiance).min(MAX_FAR_FLASH_RADIANCE);
                FarFlashSnapshot {
                    id: f.id,
                    position: f.spec.position,
                    elapsed_s: f.elapsed_s,
                    duration_s: f.spec.total_duration_s(),
                    envelope: env,
                    current_radiance: peak * env,
                }
            })
            .collect()
    }

    /// Shifts all active flash world positions by `-shift` on a floating-origin rebase.
    pub fn shift_origin(&mut self, shift: Vec3) {
        for flash in &mut self.flashes {
            flash.spec.position -= shift;
        }
    }

    /// Advances all active flashes by `dt`, pushes range-fitted HDR core and atmospheric-veil
    /// billboard jobs into `scene`, and updates `exposure`.
    pub fn step(
        &mut self,
        scene: &mut VfxScene,
        exposure: &mut FarFlashExposure,
        camera: &VfxCamera,
        dt: f32,
    ) {
        let _span = tracing::debug_span!("vfx_far_flashes", active = self.flashes.len()).entered();
        if self.flashes.is_empty() {
            exposure.update(0.0, 0.035, 0.55, dt);
            return;
        }
        ensure_far_flash_system(scene);

        let cam_fwd = (camera.target - camera.eye).normalize_or(Vec3::NEG_Z);
        let far = if camera.far.is_finite() && camera.far > 1.0 {
            camera.far
        } else {
            250.0
        };
        let life = (dt.max(1.0 / 240.0) * 1.45).max(0.012);

        let mut max_target_ev = 0.0f32;
        let mut fastest_attack = 0.035f32;
        let mut release_s = 0.55f32;
        let mut finished_instances = Vec::new();

        for flash in &mut self.flashes {
            let duration = flash.spec.total_duration_s();
            let env = flash.spec.envelope(flash.elapsed_s);
            let peak = sanitize_nonneg(flash.spec.peak_radiance).min(MAX_FAR_FLASH_RADIANCE);
            let core_rad = peak * env;

            if env > 1e-4 && core_rad > 1e-3 {
                let to_flash = flash.spec.position - camera.eye;
                let dist = to_flash.length();
                if dist > 1e-3 {
                    let dir = to_flash / dist;
                    let d_draw = dist.min(far * RANGE_FIT_FRACTION);
                    let proxy_pos = camera.eye + dir * d_draw;
                    let scale_factor = d_draw / dist;
                    let phys_r = sanitize_nonneg(flash.spec.physical_radius_m).max(0.25);
                    let core_size = (2.0 * phys_r * scale_factor).clamp(0.08, d_draw * 0.45);
                    let veil_rad = flash.spec.angular_veil_deg.clamp(1.0, 68.0).to_radians();
                    let veil_size =
                        (2.0 * d_draw * det_tan(veil_rad.min(1.18))).clamp(core_size * 2.0, d_draw * 1.25);

                    let base_rgb = sanitize_color(flash.spec.color);
                    let veil_strength = flash.spec.veil_strength.clamp(0.0, 0.25);
                    let veil_luma = (core_rad * veil_strength).clamp(0.0, 240.0);

                    if flash.instance_id.is_none_or(|id| scene.instance(id).is_none()) {
                        flash.instance_id = scene.spawn(FAR_FLASH_SYSTEM, proxy_pos, -dir, flash.spec.seed);
                    }
                    if let Some(inst_id) = flash.instance_id {
                        if let Some(inst) = scene.instance_mut(inst_id) {
                            inst.set_transform(proxy_pos, -dir, dt);
                        }
                        let core_job = SpawnJob {
                            position: proxy_pos.to_array(),
                            velocity: [0.0; 3],
                            lifetime: life,
                            size: core_size,
                            rotation: 0.0,
                            spin: 0.0,
                            color: [
                                base_rgb[0] * core_rad,
                                base_rgb[1] * core_rad,
                                base_rgb[2] * core_rad,
                                1.0,
                            ],
                            phase: 0.0,
                            initial_age: 0.0,
                        };
                        scene.push_direct_jobs(inst_id, 0, &[core_job]);

                        if veil_luma > 1e-3 {
                            let veil_job = SpawnJob {
                                position: proxy_pos.to_array(),
                                velocity: [0.0; 3],
                                lifetime: life,
                                size: veil_size,
                                rotation: 0.0,
                                spin: 0.0,
                                color: [
                                    base_rgb[0] * veil_luma,
                                    base_rgb[1] * veil_luma,
                                    base_rgb[2] * veil_luma,
                                    0.85,
                                ],
                                phase: 0.0,
                                initial_age: 0.0,
                            };
                            scene.push_direct_jobs(inst_id, 1, &[veil_job]);
                        }
                    }

                    // View-angle weighted glare illuminance driving asymmetric camera exposure response.
                    let cos_theta = dir.dot(cam_fwd);
                    let ang_weight = smoothstep(-0.15, 0.85, cos_theta);
                    let glare = core_rad * ang_weight;
                    if glare > 0.0 {
                        let ev = ((1.0 + glare / 32.0).log2() * 0.65)
                            .min(flash.spec.max_stop_down_ev.clamp(0.0, 8.0));
                        if ev > max_target_ev {
                            max_target_ev = ev;
                            fastest_attack = flash.spec.attack_s.clamp(0.005, 2.0);
                            release_s = flash.spec.release_s.clamp(0.02, 10.0);
                        }
                    }
                }
            }

            if dt.is_finite() && dt > 0.0 {
                flash.elapsed_s += dt;
            }
            if flash.elapsed_s >= duration
                && let Some(inst_id) = flash.instance_id.take()
            {
                finished_instances.push(inst_id);
            }
        }

        for inst_id in finished_instances {
            scene.stop(inst_id);
        }
        self.flashes.retain(|f| f.elapsed_s < f.spec.total_duration_s());
        exposure.update(max_target_ev, fastest_attack, release_s, dt);
    }
}

/// `Update` system (before [`crate::plugin::tick_vfx_scene`]): drives all active [`FarFlashes`]
/// and updates [`FarFlashExposure`].
pub fn drive_far_flashes(
    time: Res<Time>,
    view: Res<VfxView>,
    mut scene: ResMut<VfxScene>,
    mut flashes: ResMut<FarFlashes>,
    mut exposure: ResMut<FarFlashExposure>,
) {
    flashes.step(&mut scene, &mut exposure, &view.camera, time.delta_secs());
}

fn ensure_far_flash_system(scene: &mut VfxScene) {
    if scene.library().index(FAR_FLASH_SYSTEM).is_some() {
        return;
    }
    let def = VfxSystemDef {
        version: VFX_FORMAT_VERSION,
        name: FAR_FLASH_SYSTEM.to_string(),
        system: SystemModule {
            bounds: None,
            budget: 64,
            lod: None,
            parameters: Vec::new(),
            param_bindings: Vec::new(),
        },
        emitters: vec![
            // Emitter 0: intense range-fitted HDR core feeding multi-mip bloom.
            EmitterDef {
                name: "flash_core".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(0.0),
                    lifetime: RangeDef::from(0.05),
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Point,
                    velocity: VelocityDef::default(),
                    size: RangeDef::from(1.0),
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffffff".into(),
                    }],
                },
                update: UpdateModule::default(),
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    softness: 0.0,
                    alpha_scale: 1.0,
                    emissive: 1.0,
                    lit: false,
                    screen_floor_px: 3.0,
                    ..RenderModule::default()
                },
            },
            // Emitter 1: wide atmospheric forward-scatter / veiling-glare halo.
            EmitterDef {
                name: "flash_veil".into(),
                delay: 0.0,
                duration: None,
                spawn: SpawnModule {
                    mode: SpawnMode::Rate(0.0),
                    lifetime: RangeDef::from(0.05),
                    count_scale: 1.0,
                },
                init: InitModule {
                    shape: ShapeDef::Point,
                    velocity: VelocityDef::default(),
                    size: RangeDef::from(10.0),
                    rotation: RangeDef::from(0.0),
                    spin: RangeDef::from(0.0),
                    color: vec![ColorKey {
                        t: 0.0,
                        color: "#ffffff".into(),
                    }],
                },
                update: UpdateModule::default(),
                render: RenderModule {
                    mode: RenderMode::Billboard,
                    sprite: SpriteId::SoftDisc,
                    blend: BlendMode::Additive,
                    softness: 0.0,
                    alpha_scale: 1.0,
                    emissive: 1.0,
                    lit: false,
                    screen_floor_px: 0.0,
                    ..RenderModule::default()
                },
            },
        ],
    };
    let _ = scene.library_mut().add(def);
}

fn sanitize_color(c: [f32; 3]) -> [f32; 3] {
    let r = if c[0].is_finite() { c[0].max(0.0) } else { 1.0 };
    let g = if c[1].is_finite() { c[1].max(0.0) } else { 1.0 };
    let b = if c[2].is_finite() { c[2].max(0.0) } else { 1.0 };
    let peak = r.max(g).max(b);
    if peak > 1e-4 {
        [r / peak, g / peak, b / peak]
    } else {
        [1.0, 1.0, 1.0]
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if edge1 <= edge0 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::VfxLibrary;

    #[test]
    fn flash_envelope_and_asymmetric_exposure_curve() {
        let spec = FarFlashSpec {
            rise_s: 0.02,
            hold_s: 0.06,
            decay_s: 0.20,
            attack_s: 0.03,
            release_s: 0.60,
            max_stop_down_ev: 3.5,
            ..FarFlashSpec::default()
        };
        assert_eq!(spec.envelope(-1.0), 0.0);
        assert_eq!(spec.envelope(f32::NAN), 0.0);
        assert!((spec.envelope(0.05) - 1.0).abs() < 1e-6);
        assert_eq!(spec.envelope(0.30), 0.0);

        let mut scene = VfxScene::new(VfxLibrary::new());
        let mut flashes = FarFlashes::default();
        let mut exposure = FarFlashExposure::default();
        let cam = VfxCamera::looking_at(Vec3::ZERO, Vec3::new(0.0, 200.0, -1000.0));
        flashes.trigger(spec);
        for _ in 0..4 {
            flashes.step(&mut scene, &mut exposure, &cam, 1.0 / 60.0);
        }
        let peak_ev = exposure.stop_down_ev();
        assert!(peak_ev > 1.5, "fast attack should stop down exposure: {peak_ev}");
        assert!(exposure.linear_multiplier() < 0.5);

        for _ in 0..24 {
            flashes.step(&mut scene, &mut exposure, &cam, 1.0 / 60.0);
        }
        assert!(flashes.is_empty());
        assert!(
            exposure.stop_down_ev() > 0.1 && exposure.stop_down_ev() < peak_ev,
            "release should decay smoothly, not snap immediately"
        );
    }

    #[test]
    fn shift_origin_rebases_active_flashes() {
        let mut flashes = FarFlashes::default();
        flashes.trigger(FarFlashSpec {
            position: Vec3::new(500.0, 2000.0, -9000.0),
            ..FarFlashSpec::default()
        });
        flashes.shift_origin(Vec3::new(500.0, 0.0, -1000.0));
        let snaps = flashes.snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].position, Vec3::new(0.0, 2000.0, -8000.0));
    }
}
