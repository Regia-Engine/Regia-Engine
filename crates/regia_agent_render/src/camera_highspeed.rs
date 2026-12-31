// SPDX-License-Identifier: MPL-2.0
//! Agent methods for high-speed camera capabilities (ADR-15937, `book/agents/camera-highspeed.md`):
//! - `camera.zoom`: starts or updates a smooth multi-second [`LensZoom`] on a camera with
//!   exposure consistency and focus coupling.
//! - `camera.zoom_state`: reads a camera's [`LensZoom`], [`PhysicalCamera`], and
//!   [`MotionBlurSettings`].
//! - `camera.gimbal`: reads a camera's [`CameraGimbal`] configuration and live telemetry.
//! - `camera.set_gimbal`: attaches, updates, or removes a [`CameraGimbal`] with horizon lock and
//!   mechanical angular limits.
//! - `camera.shock_wave`: emits a deterministic [`ShockWaveEvent`] (sharp onset, decaying
//!   multi-axis tumble) and reports planned arrival steps for every listening camera.
//!
//! Error reasons (`data.reason`): `camera_missing`, `not_a_camera`, `unknown_field`,
//! `invalid_value`, `invalid_mode`, `nothing_to_remove`, `shock_no_channels`, `missing_target`.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::camera::gimbal::{CameraGimbal, GimbalAimMode, GimbalTelemetry, HorizonLockMode};
use regia_framework::camera::sensor::{ShakeEmit, ShakeField, ShakePreset, ShakeSensor, effective_sensor};
use regia_framework::camera::shock_wave::{ShockWaveEvent, ShockWaveProfile};
use regia_framework::camera::zoom::{
    LensZoom, MAX_APERTURE_F_STOPS, MAX_FOCAL_LENGTH_M, MIN_APERTURE_F_STOPS, MIN_FOCAL_LENGTH_M, ZoomCurve,
    ZoomEasing, ZoomExposurePolicy, ZoomFocusMode,
};
use regia_framework::camera::{CameraRig, CinematicCamera};
use regia_framework::shots::ShotPlayer;
use regia_render::{Camera, DepthOfFieldMode, MotionBlur, MotionBlurSettings, PhysicalCamera};
use regia_scene::Transform;
use serde_json::{Map, Value, json};

use crate::post_volumes::{check_fields, error, lens_target, missing, object};
use crate::protocol::{self, RpcError};

const MAX_LISTED: usize = 256;

const ZOOM_FIELDS: &[&str] = &[
    "entity",
    "from_mm",
    "to_mm",
    "duration_s",
    "curve",
    "easing",
    "focus_mode",
    "focus_start_m",
    "focus_target_m",
    "focus_entity",
    "focus_offset",
    "hyperfocal_coc_mm",
    "exposure_policy",
    "target_ev100",
    "aperture_ramp",
    "dof_mode",
    "min_focus_margin",
    "hold_tracking",
    "stop",
];

const GIMBAL_SET_FIELDS: &[&str] = &[
    "entity",
    "carrier",
    "mount_offset",
    "aim_mode",
    "yaw_deg",
    "pitch_deg",
    "track_point",
    "track_entity",
    "track_offset",
    "horizon_mode",
    "bank_follow",
    "max_bank_deg",
    "yaw_limit_deg",
    "pitch_limit_deg",
    "roll_limit_deg",
    "soft_stop_deg",
    "stabilization_speed",
    "max_slew_rate_deg_s",
    "enabled",
    "reset_smoothing",
    "remove",
];

const SHOCK_WAVE_FIELDS: &[&str] = &[
    "preset",
    "origin",
    "tumble_deg",
    "tumble_freq_hz",
    "translation_m",
    "onset_s",
    "tumble_decay_s",
    "rattle_deg",
    "rattle_freq_hz",
    "rattle_decay_s",
    "directional_kick",
    "reference_distance_m",
    "speed_m_s",
    "channels",
    "falloff_radius_m",
    "seed",
];

fn unsupported() -> RpcError {
    RpcError::new(
        protocol::UNSUPPORTED,
        "F0016",
        "no camera framework in this app",
        "add regia_framework::camera::CameraPlugin",
    )
}

fn invalid(reason: &str, message: impl Into<String>) -> RpcError {
    error(
        protocol::INVALID_PARAMS,
        "F0002",
        reason,
        message,
        "see book/agents/camera-highspeed.md",
    )
}

fn opt_f32(map: &Map<String, Value>, key: &str, lo: f32, hi: f32) -> Result<Option<f32>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(v) if v.is_finite() && (f64::from(lo)..=f64::from(hi)).contains(&v) => Ok(Some(v as f32)),
            _ => Err(invalid(
                "invalid_value",
                format!("`{key}` must be a finite number in {lo}..={hi}"),
            )),
        },
    }
}

fn opt_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid("invalid_value", format!("`{key}` must be a boolean"))),
    }
}

fn opt_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid("invalid_value", format!("`{key}` must be a string"))),
    }
}

fn opt_vec3(map: &Map<String, Value>, key: &str) -> Result<Option<Vec3>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) if arr.len() == 3 => {
            let mut out = [0.0f32; 3];
            for (slot, item) in out.iter_mut().zip(arr) {
                let Some(v) = item.as_f64().filter(|n| n.is_finite()) else {
                    return Err(invalid(
                        "invalid_value",
                        format!("`{key}` must be [x, y, z] finite numbers"),
                    ));
                };
                *slot = v as f32;
            }
            Ok(Some(Vec3::from_array(out)))
        }
        Some(_) => Err(invalid(
            "invalid_value",
            format!("`{key}` must be [x, y, z] finite numbers"),
        )),
    }
}

fn opt_pair(map: &Map<String, Value>, key: &str, lo: f32, hi: f32) -> Result<Option<(f32, f32)>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) if arr.len() == 2 => {
            let a = arr[0]
                .as_f64()
                .filter(|v| v.is_finite() && (f64::from(lo)..=f64::from(hi)).contains(v))
                .ok_or_else(|| {
                    invalid(
                        "invalid_value",
                        format!("`{key}` must be [min, max] in {lo}..={hi}"),
                    )
                })?;
            let b = arr[1]
                .as_f64()
                .filter(|v| v.is_finite() && (f64::from(lo)..=f64::from(hi)).contains(v))
                .ok_or_else(|| {
                    invalid(
                        "invalid_value",
                        format!("`{key}` must be [min, max] in {lo}..={hi}"),
                    )
                })?;
            Ok(Some((a as f32, b as f32)))
        }
        Some(_) => Err(invalid(
            "invalid_value",
            format!("`{key}` must be [min, max] in {lo}..={hi}"),
        )),
    }
}

fn opt_entity(map: &Map<String, Value>, key: &str) -> Result<Option<Entity>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let bits = value
                .as_u64()
                .ok_or_else(|| invalid("invalid_value", format!("`{key}` must be an entity id")))?;
            Entity::try_from_bits(bits)
                .map(Some)
                .ok_or_else(|| invalid("invalid_value", format!("{bits} is not a valid entity id")))
        }
    }
}

fn zoom_json(zoom: &LensZoom) -> Value {
    let focus = match zoom.focus {
        ZoomFocusMode::Parfocal => json!({ "mode": "parfocal" }),
        ZoomFocusMode::Rack { start_m, target_m } => json!({
            "mode": "rack",
            "start_m": start_m,
            "target_m": target_m,
        }),
        ZoomFocusMode::TrackTarget { target, offset } => json!({
            "mode": "track_target",
            "target": target.to_bits(),
            "offset": [offset.x, offset.y, offset.z],
        }),
        ZoomFocusMode::Hyperfocal {
            circle_of_confusion_m,
        } => json!({
            "mode": "hyperfocal",
            "circle_of_confusion_mm": circle_of_confusion_m * 1000.0,
        }),
    };
    let exposure = match zoom.exposure {
        ZoomExposurePolicy::Preserve => json!({ "policy": "preserve" }),
        ZoomExposurePolicy::CompensateIso { target_ev100 } => json!({
            "policy": "compensate_iso",
            "target_ev100": target_ev100,
        }),
        ZoomExposurePolicy::LockManualEv { ev100 } => json!({
            "policy": "lock_manual_ev",
            "ev100": ev100,
        }),
    };
    json!({
        "active": zoom.active,
        "start_focal_length_mm": zoom.start_focal_length_m * 1000.0,
        "target_focal_length_mm": zoom.target_focal_length_m * 1000.0,
        "current_focal_length_mm": zoom.current_focal_length_m() * 1000.0,
        "current_fov_y_deg": zoom.current_fov_y_rad().to_degrees(),
        "current_ev100": zoom.current_ev100(),
        "duration_s": zoom.duration_s,
        "elapsed_s": zoom.elapsed_s,
        "progress": zoom.progress(),
        "curve": zoom.curve.name(),
        "easing": zoom.easing.name(),
        "focus": focus,
        "exposure": exposure,
        "aperture_ramp": zoom.aperture_ramp.map(|(a, b)| [a, b]),
        "dof_mode": zoom.dof_mode.map(|m| match m {
            DepthOfFieldMode::Gaussian => "gaussian",
            DepthOfFieldMode::Bokeh => "bokeh",
        }),
        "min_focus_margin": zoom.min_focus_margin,
        "hold_tracking": zoom.hold_tracking,
    })
}

fn gimbal_json(gimbal: &CameraGimbal) -> Value {
    let tele: GimbalTelemetry = gimbal.telemetry();
    let aim = match gimbal.aim {
        GimbalAimMode::WorldAngles { yaw_rad, pitch_rad } => json!({
            "mode": "world_angles",
            "yaw_deg": yaw_rad.to_degrees(),
            "pitch_deg": pitch_rad.to_degrees(),
        }),
        GimbalAimMode::TrackPoint(pt) => json!({
            "mode": "track_point",
            "point": [pt.x, pt.y, pt.z],
        }),
        GimbalAimMode::TrackEntity { target, offset } => json!({
            "mode": "track_entity",
            "target": target.to_bits(),
            "offset": [offset.x, offset.y, offset.z],
        }),
        GimbalAimMode::CarrierForward {
            yaw_offset_rad,
            pitch_offset_rad,
        } => json!({
            "mode": "carrier_forward",
            "yaw_deg": yaw_offset_rad.to_degrees(),
            "pitch_deg": pitch_offset_rad.to_degrees(),
        }),
    };
    let horizon = match gimbal.horizon {
        HorizonLockMode::Locked => json!({ "mode": "locked" }),
        HorizonLockMode::LockedWithBank {
            bank_follow,
            max_roll_rad,
        } => json!({
            "mode": "locked_with_bank",
            "bank_follow": bank_follow,
            "max_bank_deg": max_roll_rad.to_degrees(),
        }),
        HorizonLockMode::Free => json!({ "mode": "free" }),
    };
    json!({
        "enabled": gimbal.enabled,
        "carrier": gimbal.carrier.map(Entity::to_bits),
        "mount_offset": [gimbal.mount_offset.x, gimbal.mount_offset.y, gimbal.mount_offset.z],
        "aim": aim,
        "horizon": horizon,
        "limits": {
            "yaw_deg": gimbal.limits.yaw_rad.map(|(a, b)| [a.to_degrees(), b.to_degrees()]),
            "pitch_deg": [gimbal.limits.pitch_rad.0.to_degrees(), gimbal.limits.pitch_rad.1.to_degrees()],
            "roll_deg": [gimbal.limits.roll_rad.0.to_degrees(), gimbal.limits.roll_rad.1.to_degrees()],
            "soft_stop_deg": gimbal.limits.soft_stop_rad.to_degrees(),
        },
        "stabilization_speed": gimbal.stabilization_speed,
        "max_slew_rate_deg_s": if gimbal.max_slew_rate_rad_s.is_finite() {
            Value::from(gimbal.max_slew_rate_rad_s.to_degrees())
        } else {
            Value::Null
        },
        "telemetry": {
            "local_yaw_deg": tele.local_yaw_rad.to_degrees(),
            "local_pitch_deg": tele.local_pitch_rad.to_degrees(),
            "local_roll_deg": tele.local_roll_rad.to_degrees(),
            "world_roll_deg": tele.world_roll_rad.to_degrees(),
            "yaw_limited": tele.yaw_limited,
            "pitch_limited": tele.pitch_limited,
            "roll_limited": tele.roll_limited,
            "slew_limited": tele.slew_limited,
        },
    })
}

/// `camera.zoom_state { entity? }`: reads a camera's [`LensZoom`] and [`MotionBlurSettings`].
#[doc(hidden)]
pub fn zoom_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, &["entity"])?;
    let entity = lens_target(world, map)?;
    let zoom = world.get::<LensZoom>(entity).cloned();
    let phys = world.get::<PhysicalCamera>(entity).copied();
    let mb = world.get::<MotionBlurSettings>(entity).copied();
    Ok(json!({
        "entity": entity.to_bits(),
        "has_zoom": zoom.is_some(),
        "zoom": zoom.as_ref().map(zoom_json),
        "focal_length_mm": phys.and_then(|p| p.focal_length).map(|m| m * 1000.0),
        "focal_distance_m": phys.map(|p| p.focal_distance),
        "ev100": phys.map(|p| p.ev100()),
        "max_blur_fraction": mb.map_or(MotionBlur::MAX_BLUR_FRACTION, |m| m.sanitized_max_blur_fraction()),
    }))
}

/// `camera.zoom { entity?, from_mm?, to_mm?, duration_s?, ... }`: starts or updates a smooth
/// optical zoom on a camera (inserting [`PhysicalCamera`] and [`LensZoom`] if absent).
#[doc(hidden)]
pub fn zoom(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, ZOOM_FIELDS)?;
    let entity = lens_target(world, map)?;

    let stop = opt_bool(map, "stop")?.unwrap_or(false);
    let min_mm = MIN_FOCAL_LENGTH_M * 1000.0;
    let max_mm = MAX_FOCAL_LENGTH_M * 1000.0;
    let from_mm = opt_f32(map, "from_mm", min_mm, max_mm)?;
    let to_mm = opt_f32(map, "to_mm", min_mm, max_mm)?;
    let duration_s = opt_f32(map, "duration_s", 0.0, 600.0)?;
    let curve = match opt_str(map, "curve")? {
        Some(name) => Some(ZoomCurve::from_name(name).ok_or_else(|| {
            invalid(
                "invalid_mode",
                format!("unknown zoom curve {name:?}; use optical or linear"),
            )
        })?),
        None => None,
    };
    let easing = match opt_str(map, "easing")? {
        Some(name) => Some(ZoomEasing::from_name(name).ok_or_else(|| {
            invalid(
                "invalid_mode",
                format!("unknown zoom easing {name:?}; use smoothstep, smootherstep, linear or ease_out"),
            )
        })?),
        None => None,
    };
    let focus_mode = opt_str(map, "focus_mode")?;
    let focus_start_m = opt_f32(map, "focus_start_m", 0.05, 10_000.0)?;
    let focus_target_m = opt_f32(map, "focus_target_m", 0.05, 10_000.0)?;
    let focus_entity = opt_entity(map, "focus_entity")?;
    let focus_offset = opt_vec3(map, "focus_offset")?;
    let hyperfocal_coc_mm = opt_f32(map, "hyperfocal_coc_mm", 0.001, 1.0)?;

    let exposure_policy = opt_str(map, "exposure_policy")?;
    let target_ev100 = opt_f32(map, "target_ev100", -20.0, 30.0)?;
    let aperture_ramp = match map.get("aperture_ramp") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(_) => Some(opt_pair(
            map,
            "aperture_ramp",
            MIN_APERTURE_F_STOPS,
            MAX_APERTURE_F_STOPS,
        )?),
    };
    let dof_mode = match opt_str(map, "dof_mode")? {
        None => None,
        Some("off") => Some(None),
        Some("gaussian") => Some(Some(DepthOfFieldMode::Gaussian)),
        Some("bokeh") => Some(Some(DepthOfFieldMode::Bokeh)),
        Some(other) => {
            return Err(invalid(
                "invalid_mode",
                format!("unknown dof_mode {other:?}; use off, gaussian or bokeh"),
            ));
        }
    };
    let min_focus_margin = opt_f32(map, "min_focus_margin", 1.05, 10.0)?;
    let hold_tracking = opt_bool(map, "hold_tracking")?;

    let existing_phys = world.get::<PhysicalCamera>(entity).copied();
    let mut phys = existing_phys.unwrap_or_default();
    let existing_zoom = world.get::<LensZoom>(entity).cloned();
    let mut zoom = existing_zoom.clone().unwrap_or_default();

    if let Some(c) = curve {
        zoom.curve = c;
    }
    if let Some(e) = easing {
        zoom.easing = e;
    }
    if let Some(mode) = focus_mode {
        zoom.focus = match mode {
            "parfocal" => ZoomFocusMode::Parfocal,
            "rack" => ZoomFocusMode::Rack {
                start_m: focus_start_m.unwrap_or(phys.focal_distance),
                target_m: focus_target_m.ok_or_else(|| {
                    invalid("invalid_value", "`focus_mode: rack` requires `focus_target_m`")
                })?,
            },
            "track_target" => ZoomFocusMode::TrackTarget {
                target: focus_entity.ok_or_else(|| {
                    invalid(
                        "missing_target",
                        "`focus_mode: track_target` requires `focus_entity`",
                    )
                })?,
                offset: focus_offset.unwrap_or(Vec3::ZERO),
            },
            "hyperfocal" => ZoomFocusMode::Hyperfocal {
                circle_of_confusion_m: hyperfocal_coc_mm.unwrap_or(0.018) / 1000.0,
            },
            other => {
                return Err(invalid(
                    "invalid_mode",
                    format!("unknown focus_mode {other:?}; use parfocal, rack, track_target or hyperfocal"),
                ));
            }
        };
    }
    if let Some(policy) = exposure_policy {
        zoom.exposure = match policy {
            "preserve" => ZoomExposurePolicy::Preserve,
            "compensate_iso" => ZoomExposurePolicy::CompensateIso { target_ev100 },
            "lock_manual_ev" => ZoomExposurePolicy::LockManualEv {
                ev100: target_ev100.ok_or_else(|| {
                    invalid(
                        "invalid_value",
                        "`exposure_policy: lock_manual_ev` requires `target_ev100`",
                    )
                })?,
            },
            other => {
                return Err(invalid(
                    "invalid_mode",
                    format!(
                        "unknown exposure_policy {other:?}; use preserve, compensate_iso or lock_manual_ev"
                    ),
                ));
            }
        };
    }
    if let Some(ramp) = aperture_ramp {
        zoom.aperture_ramp = ramp;
    }
    if let Some(mode) = dof_mode {
        zoom.dof_mode = mode;
    }
    if let Some(m) = min_focus_margin {
        zoom.min_focus_margin = m;
    }
    if let Some(h) = hold_tracking {
        zoom.hold_tracking = h;
    }

    if stop {
        zoom.stop();
    } else if let Some(target_mm) = to_mm {
        let start_m = from_mm
            .map(|mm| mm / 1000.0)
            .unwrap_or_else(|| phys.focal_length.unwrap_or(zoom.current_focal_length_m()));
        let dur = duration_s.unwrap_or(0.0);
        if !zoom.start(start_m, target_mm / 1000.0, dur) {
            return Err(invalid("invalid_value", "invalid zoom focal length or duration"));
        }
        // Apply t=0 immediately so focal_length / FOV reflect the zoom start on the same frame.
        let cam_pos = world
            .get::<Transform>(entity)
            .map_or(Vec3::ZERO, |t| t.translation);
        let tracked = match zoom.focus {
            ZoomFocusMode::TrackTarget { target, .. } => {
                world.get::<Transform>(target).map(|t| t.translation)
            }
            _ => None,
        };
        let mut cam_opt = world.get::<Camera>(entity).cloned();
        zoom.step(0.0, cam_pos, tracked, &mut phys, cam_opt.as_mut());
        if let Some(updated_cam) = cam_opt {
            world.entity_mut(entity).insert(updated_cam);
        }
    }

    if existing_phys.is_none() || to_mm.is_some() {
        world.entity_mut(entity).insert(phys);
    }
    let reply = zoom_json(&zoom);
    world.entity_mut(entity).insert(zoom);
    Ok(json!({
        "entity": entity.to_bits(),
        "created": existing_zoom.is_none(),
        "zoom": reply,
    }))
}

/// `camera.gimbal { entity? }`: reads a camera's [`CameraGimbal`] configuration and telemetry.
#[doc(hidden)]
pub fn gimbal_get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, &["entity"])?;
    let entity = lens_target(world, map)?;
    let gimbal = world.get::<CameraGimbal>(entity);
    Ok(json!({
        "entity": entity.to_bits(),
        "has_gimbal": gimbal.is_some(),
        "gimbal": gimbal.map(gimbal_json),
    }))
}

/// `camera.set_gimbal { entity?, ... }`: attaches, updates, or removes a [`CameraGimbal`].
#[doc(hidden)]
pub fn gimbal_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, GIMBAL_SET_FIELDS)?;
    let entity = lens_target(world, map)?;
    let existing = world.get::<CameraGimbal>(entity).cloned();

    if opt_bool(map, "remove")?.unwrap_or(false) {
        if map.keys().any(|k| k != "remove" && k != "entity") {
            return Err(invalid(
                "invalid_value",
                "`remove: true` cannot be combined with gimbal settings",
            ));
        }
        if existing.is_none() {
            return Err(missing(
                "nothing_to_remove",
                format!("camera {} has no CameraGimbal", entity.to_bits()),
                "camera has no gimbal attached",
            ));
        }
        world.entity_mut(entity).remove::<CameraGimbal>();
        return Ok(json!({
            "entity": entity.to_bits(),
            "created": false,
            "removed": true,
            "gimbal": Value::Null,
        }));
    }

    let mut gimbal = existing.clone().unwrap_or_default();

    if map.contains_key("carrier") {
        gimbal.carrier = opt_entity(map, "carrier")?;
    }
    if let Some(offset) = opt_vec3(map, "mount_offset")? {
        gimbal.mount_offset = offset;
    }

    let yaw_deg = opt_f32(map, "yaw_deg", -3600.0, 3600.0)?;
    let pitch_deg = opt_f32(map, "pitch_deg", -90.0, 90.0)?;
    let track_point = opt_vec3(map, "track_point")?;
    let track_entity = opt_entity(map, "track_entity")?;
    let track_offset = opt_vec3(map, "track_offset")?;

    if let Some(mode) = opt_str(map, "aim_mode")? {
        gimbal.aim = match mode {
            "world_angles" => GimbalAimMode::WorldAngles {
                yaw_rad: yaw_deg.unwrap_or(0.0).to_radians(),
                pitch_rad: pitch_deg.unwrap_or(0.0).to_radians(),
            },
            "track_point" => GimbalAimMode::TrackPoint(track_point.ok_or_else(|| {
                invalid("missing_target", "`aim_mode: track_point` requires `track_point`")
            })?),
            "track_entity" => GimbalAimMode::TrackEntity {
                target: track_entity.ok_or_else(|| {
                    invalid(
                        "missing_target",
                        "`aim_mode: track_entity` requires `track_entity`",
                    )
                })?,
                offset: track_offset.unwrap_or(Vec3::ZERO),
            },
            "carrier_forward" => GimbalAimMode::CarrierForward {
                yaw_offset_rad: yaw_deg.unwrap_or(0.0).to_radians(),
                pitch_offset_rad: pitch_deg.unwrap_or(0.0).to_radians(),
            },
            other => {
                return Err(invalid(
                    "invalid_mode",
                    format!(
                        "unknown aim_mode {other:?}; use world_angles, track_point, track_entity or carrier_forward"
                    ),
                ));
            }
        };
    } else if yaw_deg.is_some() || pitch_deg.is_some() {
        match &mut gimbal.aim {
            GimbalAimMode::WorldAngles { yaw_rad, pitch_rad } => {
                if let Some(y) = yaw_deg {
                    *yaw_rad = y.to_radians();
                }
                if let Some(p) = pitch_deg {
                    *pitch_rad = p.to_radians();
                }
            }
            GimbalAimMode::CarrierForward {
                yaw_offset_rad,
                pitch_offset_rad,
            } => {
                if let Some(y) = yaw_deg {
                    *yaw_offset_rad = y.to_radians();
                }
                if let Some(p) = pitch_deg {
                    *pitch_offset_rad = p.to_radians();
                }
            }
            _ => {}
        }
    }

    let bank_follow = opt_f32(map, "bank_follow", 0.0, 1.0)?;
    let max_bank_deg = opt_f32(map, "max_bank_deg", 0.0, 180.0)?;
    if let Some(mode) = opt_str(map, "horizon_mode")? {
        gimbal.horizon = match mode {
            "locked" => HorizonLockMode::Locked,
            "locked_with_bank" => HorizonLockMode::LockedWithBank {
                bank_follow: bank_follow.unwrap_or(0.25),
                max_roll_rad: max_bank_deg.unwrap_or(20.0).to_radians(),
            },
            "free" => HorizonLockMode::Free,
            other => {
                return Err(invalid(
                    "invalid_mode",
                    format!("unknown horizon_mode {other:?}; use locked, locked_with_bank or free"),
                ));
            }
        };
    }

    if map.contains_key("yaw_limit_deg") {
        gimbal.limits.yaw_rad =
            opt_pair(map, "yaw_limit_deg", -180.0, 180.0)?.map(|(a, b)| (a.to_radians(), b.to_radians()));
    }
    if let Some((a, b)) = opt_pair(map, "pitch_limit_deg", -90.0, 90.0)? {
        gimbal.limits.pitch_rad = (a.to_radians(), b.to_radians());
    }
    if let Some((a, b)) = opt_pair(map, "roll_limit_deg", -180.0, 180.0)? {
        gimbal.limits.roll_rad = (a.to_radians(), b.to_radians());
    }
    if let Some(soft) = opt_f32(map, "soft_stop_deg", 0.0, 45.0)? {
        gimbal.limits.soft_stop_rad = soft.to_radians();
    }
    if let Some(speed) = opt_f32(map, "stabilization_speed", 0.0, 500.0)? {
        gimbal.stabilization_speed = speed;
    }
    if map.contains_key("max_slew_rate_deg_s") {
        gimbal.max_slew_rate_rad_s = match opt_f32(map, "max_slew_rate_deg_s", 0.0, 36000.0)? {
            Some(deg) if deg > 0.0 => deg.to_radians(),
            _ => f32::INFINITY,
        };
    }
    if let Some(enabled) = opt_bool(map, "enabled")? {
        gimbal.enabled = enabled;
    }
    if opt_bool(map, "reset_smoothing")?.unwrap_or(false) {
        gimbal.reset_smoothing();
    }

    let reply = gimbal_json(&gimbal);
    world
        .entity_mut(entity)
        .insert((gimbal, regia_render::CameraFullOrientation));
    Ok(json!({
        "entity": entity.to_bits(),
        "created": existing.is_none(),
        "removed": false,
        "gimbal": reply,
    }))
}

/// `camera.shock_wave { preset?, origin?, tumble_deg?, ... }`: emits a deterministic
/// [`ShockWaveEvent`] and reports planned arrival frames for listening cameras.
#[doc(hidden)]
pub fn shock_wave(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(field) = world.get_resource::<ShakeField>().cloned() else {
        return Err(unsupported());
    };
    let map = object(params)?;
    check_fields(map, SHOCK_WAVE_FIELDS)?;

    let preset_name = opt_str(map, "preset")?.unwrap_or("crater_blast");
    let mut profile = match preset_name {
        "crater_blast" | "shock_wave" => ShockWaveProfile::crater_blast(),
        "sonic_boom" => ShockWaveProfile::sonic_boom(),
        other => {
            return Err(invalid(
                "invalid_mode",
                format!("unknown shock_wave preset {other:?}; use crater_blast or sonic_boom"),
            ));
        }
    };

    if let Some(tumble_deg) = opt_vec3(map, "tumble_deg")? {
        profile.tumble_rad = [
            tumble_deg.x.abs().min(720.0).to_radians(),
            tumble_deg.y.abs().min(720.0).to_radians(),
            tumble_deg.z.abs().min(720.0).to_radians(),
        ];
    }
    if let Some(freq) = opt_vec3(map, "tumble_freq_hz")? {
        profile.tumble_freq_hz = [
            freq.x.clamp(0.05, 60.0),
            freq.y.clamp(0.05, 60.0),
            freq.z.clamp(0.05, 60.0),
        ];
    }
    if let Some(v) = opt_f32(map, "translation_m", 0.0, 50.0)? {
        profile.translation_m = v;
    }
    if let Some(v) = opt_f32(map, "onset_s", 0.002, 2.0)? {
        profile.onset_s = v;
    }
    if let Some(v) = opt_f32(map, "tumble_decay_s", 0.05, 10.0)? {
        profile.tumble_decay_s = v;
    }
    if let Some(v) = opt_f32(map, "rattle_deg", 0.0, 90.0)? {
        profile.rattle_rad = v.to_radians();
    }
    if let Some(v) = opt_f32(map, "rattle_freq_hz", 1.0, 60.0)? {
        profile.rattle_freq_hz = v;
    }
    if let Some(v) = opt_f32(map, "rattle_decay_s", 0.02, 10.0)? {
        profile.rattle_decay_s = v;
    }
    if let Some(v) = opt_f32(map, "directional_kick", 0.0, 1.0)? {
        profile.directional_kick = v;
    }
    if let Some(v) = opt_f32(map, "reference_distance_m", 0.1, 100_000.0)? {
        profile.reference_distance_m = v;
    }
    if let Some(v) = opt_f32(map, "speed_m_s", 1.0, 100_000.0)? {
        profile.speed_m_s = v;
    }

    let origin = opt_vec3(map, "origin")?;
    let channels = match map.get("channels") {
        None | Some(Value::Null) => ShakeSensor::DEFAULT_CHANNELS,
        Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
            invalid(
                "invalid_value",
                "`channels` must be an integer bitmask in 0..=4294967295",
            )
        })?,
    };
    if channels == 0 {
        return Err(invalid(
            "shock_no_channels",
            "`channels` is 0: no camera can hear the shock wave",
        ));
    }
    let falloff_radius_m = opt_f32(map, "falloff_radius_m", 0.1, 10_000_000.0)?;
    let seed = match map.get("seed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| invalid("invalid_value", "`seed` must be an unsigned integer"))?,
        ),
    };

    let event = ShockWaveEvent {
        origin,
        profile,
        channels,
        falloff_radius_m: falloff_radius_m.unwrap_or(f32::INFINITY),
        seed,
    };

    // Preview listening cameras before queuing the event for next PostUpdate.
    let driven = world
        .get_resource::<ShotPlayer>()
        .and_then(ShotPlayer::driven_camera);
    let mut cam_ids: Vec<Entity> = {
        let mut q = world.query_filtered::<Entity, With<Transform>>();
        q.iter(world)
            .filter(|&e| {
                world.get::<Camera>(e).is_some()
                    || world.get::<CameraRig>(e).is_some()
                    || world.get::<ShakeSensor>(e).is_some()
                    || world.get::<CinematicCamera>(e).is_some()
                    || driven == Some(e)
            })
            .collect()
    };
    cam_ids.sort_by_key(|e| e.to_bits());

    let preview_seed = seed.unwrap_or_else(|| field.next_seed());
    let mut listeners = Vec::new();
    for entity in cam_ids {
        let Some(tf) = world.get::<Transform>(entity) else {
            continue;
        };
        let rig = world.get::<CameraRig>(entity).is_some();
        let cinematic = world.get::<CinematicCamera>(entity).is_some() || driven == Some(entity);
        let Some(sensor) = effective_sensor(world.get::<ShakeSensor>(entity), rig, cinematic) else {
            continue;
        };
        if !sensor.listens(channels) {
            continue;
        }
        let distance_m = origin.map_or(0.0, |o| (tf.translation - o).length());
        let factor = ShakeEmit {
            origin,
            channels,
            preset: ShakePreset::ShockWave(profile),
            falloff_radius_m: event.falloff_radius_m,
            travel_speed_m_s: None,
        }
        .falloff_factor(distance_m);
        if let Some(shake) = profile.to_shake(distance_m, factor, None, preview_seed) {
            let delay_s = profile.delay_f64(distance_m);
            listeners.push(json!({
                "entity": entity.to_bits(),
                "distance_m": distance_m,
                "gain": sensor.effective_gain(),
                "delay_s": delay_s,
                "delay_steps": field.delay_steps(delay_s),
                "peak": shake.peak(),
                "duration_s": shake.duration_s(),
            }));
        }
    }
    let listening = listeners.len();
    listeners.truncate(MAX_LISTED);

    if world.write_message(event).is_none() {
        return Err(unsupported());
    }

    Ok(json!({
        "emitted": true,
        "preset": preset_name,
        "origin": origin.map(|o| [o.x, o.y, o.z]),
        "channels": channels,
        "seed": preview_seed,
        "fixed_hz": field.fixed_hz(),
        "listening": listening,
        "listeners": listeners,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_framework::camera::CameraPlugin;
    use regia_scene::GlobalTransform;
    use std::time::Duration;

    fn test_app() -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, CameraPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
                1.0 / 60.0,
            )));
        let cam = app
            .world_mut()
            .spawn((
                Camera::default(),
                Transform::IDENTITY,
                GlobalTransform(Transform::IDENTITY.compute_affine()),
                ShakeSensor::default(),
            ))
            .id();
        (app, cam)
    }

    #[test]
    fn zoom_and_zoom_state_round_trip() -> Result<(), RpcError> {
        let (mut app, cam) = test_app();
        let started = zoom(
            app.world_mut(),
            &json!({
                "entity": cam.to_bits(),
                "from_mm": 24.0,
                "to_mm": 240.0,
                "duration_s": 2.0,
                "curve": "optical",
                "easing": "smoothstep",
                "exposure_policy": "compensate_iso",
                "aperture_ramp": [2.8, 5.6],
                "dof_mode": "bokeh"
            }),
        )?;
        assert_eq!(started["created"], json!(true));
        assert_eq!(started["zoom"]["active"], json!(true));

        for _ in 0..120 {
            app.update();
        }
        let state = zoom_state(app.world_mut(), &json!({ "entity": cam.to_bits() }))?;
        assert_eq!(state["has_zoom"], json!(true));
        let focal = state["focal_length_mm"].as_f64().unwrap_or(0.0);
        assert!((focal - 240.0).abs() < 0.5, "got {focal}");
        Ok(())
    }

    #[test]
    fn gimbal_set_get_and_remove_round_trip() -> Result<(), RpcError> {
        let (mut app, cam) = test_app();
        let carrier = app
            .world_mut()
            .spawn(Transform::from_rotation(regia_core::math::Quat::from_rotation_z(
                30.0_f32.to_radians(),
            )))
            .id();
        let set_res = gimbal_set(
            app.world_mut(),
            &json!({
                "entity": cam.to_bits(),
                "carrier": carrier.to_bits(),
                "aim_mode": "carrier_forward",
                "horizon_mode": "locked",
                "roll_limit_deg": [-45.0, 45.0],
                "stabilization_speed": 0.0
            }),
        )?;
        assert_eq!(set_res["created"], json!(true));
        app.update();
        let got = gimbal_get(app.world_mut(), &json!({ "entity": cam.to_bits() }))?;
        assert_eq!(got["has_gimbal"], json!(true));
        let world_roll = got["gimbal"]["telemetry"]["world_roll_deg"]
            .as_f64()
            .unwrap_or(99.0);
        assert!(world_roll.abs() < 0.1, "world_roll={world_roll}");

        let removed = gimbal_set(
            app.world_mut(),
            &json!({ "entity": cam.to_bits(), "remove": true }),
        )?;
        assert_eq!(removed["removed"], json!(true));
        Ok(())
    }

    #[test]
    fn shock_wave_rpc_emits_and_plans_delay() -> Result<(), RpcError> {
        let (mut app, cam) = test_app();
        app.world_mut().get_mut::<Transform>(cam).expect("tf").translation = Vec3::new(343.0, 0.0, 0.0);
        app.update();
        let res = shock_wave(
            app.world_mut(),
            &json!({
                "preset": "crater_blast",
                "origin": [0.0, 0.0, 0.0],
                "seed": 123
            }),
        )?;
        assert_eq!(res["emitted"], json!(true));
        assert_eq!(res["listening"], json!(1));
        assert_eq!(res["listeners"][0]["delay_steps"], json!(60));
        Ok(())
    }
}
