// SPDX-License-Identifier: MPL-2.0
//! ReSTIR GI on the agent protocol (ADR-3349, ADR-4001, `book/agents/restir-gi.md`).
//!
//! `render.restir_gi` reads the profile switch, device offer, settings and last-frame fallback,
//! history and work counters. `render.set_restir_gi` changes the opt-in and reuse settings.
//! Unsupported hardware is a successful `sdf_probes` fallback, never an RPC error, with one
//! exception: turning history confidence on (`confidence: true`, ADR-16976) on a probed device
//! without ray queries is refused with `data.error_code` `gi_confidence_unsupported`, because
//! nothing there can trace a previous sample again.

use regia_app::prelude::*;
use regia_render::gi_denoise::GiDenoiseError;
use regia_render::gi_denoise::confidence::{
    MAX_CONFIDENCE_DIVISOR, MAX_CONFIDENCE_PASSES, MIN_CONFIDENCE_DIVISOR,
};
use regia_render::hwrt::last_device_report;
use regia_render::restir_gi::{RestirGiMemory, RestirGiReport, RestirGiSettings, RestirGiWork};
use regia_render::{GpuTimings, RenderDevice, RenderSettings, RuntimeRenderer};
use serde_json::{Map, Value, json};

use crate::post_volumes::{check_fields, object};
use crate::protocol::RpcError;

const SET_FIELDS: &[&str] = &[
    "enabled",
    "temporal",
    "spatial_taps",
    "history_cap",
    "reset_history",
    "confidence",
    "confidence_divisor",
    "confidence_passes",
];

/// A whole number in `range` under `key`, when the key is given.
fn whole(
    map: &Map<String, Value>,
    key: &str,
    range: std::ops::RangeInclusive<u32>,
) -> Result<Option<u32>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| range.contains(v))
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`{key}` must be an integer from {} to {}, got {value}",
                    range.start(),
                    range.end()
                ))
            }),
    }
}

/// Whether the app's device has ray queries. The device in `world` answers when there is one: the
/// last device report is process-wide and may describe another app's device. `None` before any
/// device exists.
fn device_ray_queries(world: &World) -> Option<bool> {
    world
        .get_resource::<RenderDevice>()
        .map(|device| {
            device
                .device
                .features()
                .contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
        })
        .or_else(|| last_device_report().map(|report| report.device_ray_query))
}

/// The refusal for history confidence on a device that cannot trace a previous sample again.
fn confidence_unsupported() -> RpcError {
    let error = GiDenoiseError::ConfidenceUnsupported(
        "this device has no ray queries, so a previous sample cannot be traced again; the color-based \
         history check stays in use"
            .into(),
    );
    let mut err = RpcError::invalid_params(error.to_string());
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("error_code".into(), json!(error.code()));
    }
    err
}

fn missing_settings() -> RpcError {
    RpcError::not_found(
        "no RenderSettings resource: this app has no render profile",
        "add regia_render::RenderPlugin (it inserts RenderSettings)",
    )
}

fn missing_renderer() -> RpcError {
    RpcError::not_found(
        "no RuntimeRenderer resource: ReSTIR GI settings and history live in the renderer",
        "add regia_render::RenderPlugin, or set only `enabled` to change the profile for a later renderer",
    )
}

fn work_json(work: RestirGiWork) -> Value {
    json!({
        "rays": work.rays,
        "initial_rays": work.initial_rays,
        "shadow_rays": work.shadow_rays,
        "visibility_rays": work.visibility_rays,
        "temporal_reused": work.temporal_reused,
        "spatial_reused": work.spatial_reused,
        "history_rejections": work.history_rejections,
        "validation_rejections": work.validation_rejections,
        "initial_hits": work.initial_hits,
        "sky_samples": work.sky_samples,
        "sun_visible": work.sun_visible,
        "probe_lum_sum": work.probe_lum_sum,
        "motion_rejections": work.motion_rejections,
        "retrace_rays": work.retrace_rays,
        "retrace_samples": work.retrace_samples,
        "retrace_changed": work.retrace_changed,
    })
}

fn settings_json(settings: &RestirGiSettings) -> Value {
    json!({
        "rays": 1,
        "temporal": settings.temporal,
        "history_cap": settings.history_cap,
        "spatial_taps": settings.spatial_taps,
        "spatial_radius_px": settings.spatial_radius_px,
        "spatial_cap": settings.spatial_cap,
        "depth_tolerance": settings.depth_tolerance,
        "normal_tolerance": settings.normal_tolerance,
        "validation_interval": settings.validation_interval,
        "denoise": {
            "alpha_color": settings.denoise.alpha_color,
            "alpha_moments": settings.denoise.alpha_moments,
            "max_history": settings.denoise.max_history,
            "atrous_iterations": settings.denoise.atrous_iterations,
            "antilag_sigma": settings.denoise.antilag_sigma,
            "confidence": settings.denoise.confidence,
            "confidence_divisor": settings.denoise.confidence_divisor,
            "confidence_passes": settings.denoise.confidence_passes,
            "confidence_sensitivity": settings.denoise.confidence_sensitivity,
        },
    })
}

/// `frame.memory`: every buffer and texture the feature holds, with exact sums (ADR-10164).
fn memory_json(memory: &RestirGiMemory) -> Value {
    let allocations: Vec<Value> = memory
        .allocations
        .iter()
        .map(|a| {
            json!({
                "label": a.label,
                "kind": a.kind.as_str(),
                "bytes": a.bytes,
                "per_size": a.per_size,
            })
        })
        .collect();
    json!({
        "total_bytes": memory.total_bytes(),
        "buffers": memory.buffers(),
        "buffer_bytes": memory.buffer_bytes(),
        "textures": memory.textures(),
        "texture_bytes": memory.texture_bytes(),
        "per_size_bytes": memory.per_size_bytes(),
        "allocations": allocations,
    })
}

fn frame_json(report: &RestirGiReport, memory: &RestirGiMemory, gpu: &GpuTimings) -> Value {
    // Timings can resolve later than the frame report. Keep the sample identity with the cost.
    let confidence_gpu = gpu.gi_confidence_ms().map(|ms| {
        let stages = gpu.gi_confidence_stages_ms;
        json!({
            "frame_id": gpu.frame_id,
            "sample_id": gpu.sample_id,
            "ms": ms,
            "retrace_ms": stages[0],
            "init_ms": stages[1],
            "filters_ms": &stages[2..],
        })
    });
    let fallback = report.fallback.map(|reason| {
        json!({
            "path": "sdf_probes",
            "reason": reason.as_str(),
            "message": reason.message(),
        })
    });
    json!({
        "active": report.active,
        "path": if report.active { "restir_gi" } else { "sdf_probes" },
        "fallback": fallback,
        "frames": report.frames,
        "resets": report.resets,
        "resource_builds": report.resource_builds,
        "bind_group_builds": report.bind_group_builds,
        "size": { "width": report.size.0, "height": report.size.1 },
        "history": {
            "valid": report.history_valid,
            "resets": report.resets,
        },
        "work": report.work.map(work_json),
        "total_work": work_json(report.total_work),
        "confidence_gpu": confidence_gpu,
        "hit_material": report.hit_material.as_str(),
        "last_error": report.last_error,
        "memory": memory_json(memory),
    })
}

fn state(world: &World) -> Result<Value, RpcError> {
    let settings = world
        .get_resource::<RenderSettings>()
        .ok_or_else(missing_settings)?;
    let renderer = world.get_resource::<RuntimeRenderer>();
    let device = last_device_report().map(|report| {
        json!({
            "probed": true,
            "ray_query": report.device_ray_query,
            "vertex_return": report.probe.vertex_return,
            "reason": report.reason().code(),
            "message": report.reason().message(),
        })
    });
    Ok(json!({
        "enabled": settings.profile.restir_gi,
        "preset": settings.preset().map(|preset| preset.name()),
        "device": device,
        "settings": renderer.map_or_else(|| settings_json(&RestirGiSettings::default()), |r| settings_json(&r.0.restir_gi_settings())),
        "frame": renderer.map_or(Value::Null, |r| frame_json(&r.0.restir_gi_report(), &r.0.restir_gi_memory(), &r.0.gpu_timings())),
    }))
}

/// `render.restir_gi`: profile, device, settings and last-frame state.
#[doc(hidden)]
pub fn report(world: &World) -> Result<Value, RpcError> {
    state(world)
}

fn boolean(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, RpcError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(RpcError::invalid_params(format!(
            "`{key}` must be true or false, got {other}"
        ))),
    }
}

/// `render.set_restir_gi`: enable and/or change temporal or spatial reuse, or reset history.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, SET_FIELDS)?;
    let enabled = boolean(map, "enabled")?;
    let temporal = boolean(map, "temporal")?;
    let reset_history = boolean(map, "reset_history")?.unwrap_or(false);
    let spatial_taps = match map.get("spatial_taps") {
        None | Some(Value::Null) => None,
        Some(value) => match value
            .as_u64()
            .filter(|v| *v <= u64::from(RestirGiSettings::MAX_SPATIAL_TAPS))
        {
            Some(value) => Some(value as u32),
            None => {
                return Err(RpcError::invalid_params(format!(
                    "`spatial_taps` must be an integer from 0 to {}, got {value}",
                    RestirGiSettings::MAX_SPATIAL_TAPS
                )));
            }
        },
    };
    let history_cap = match map.get("history_cap") {
        None | Some(Value::Null) => None,
        Some(value) => match value
            .as_f64()
            .filter(|v| v.is_finite() && (1.0..=500.0).contains(v))
        {
            Some(value) => Some(value as f32),
            None => {
                return Err(RpcError::invalid_params(format!(
                    "`history_cap` must be a number from 1 to 500, got {value}"
                )));
            }
        },
    };
    let confidence = boolean(map, "confidence")?;
    let confidence_divisor = whole(
        map,
        "confidence_divisor",
        MIN_CONFIDENCE_DIVISOR..=MAX_CONFIDENCE_DIVISOR,
    )?;
    let confidence_passes = whole(map, "confidence_passes", 0..=MAX_CONFIDENCE_PASSES)?;
    let changes_confidence =
        confidence.is_some() || confidence_divisor.is_some() || confidence_passes.is_some();
    if enabled.is_none()
        && temporal.is_none()
        && spatial_taps.is_none()
        && history_cap.is_none()
        && !changes_confidence
        && !map.contains_key("reset_history")
    {
        return Err(RpcError::invalid_params(
            "give `enabled`, `temporal`, `spatial_taps`, `history_cap`, `confidence`, `confidence_divisor`, \
             `confidence_passes` and/or `reset_history`",
        ));
    }
    if confidence == Some(true) && device_ray_queries(world) == Some(false) {
        return Err(confidence_unsupported());
    }
    let changes_renderer = temporal.is_some()
        || spatial_taps.is_some()
        || history_cap.is_some()
        || changes_confidence
        || reset_history;
    if changes_renderer && world.get_resource::<RuntimeRenderer>().is_none() {
        return Err(missing_renderer());
    }
    if world.get_resource::<RenderSettings>().is_none() {
        return Err(missing_settings());
    }
    let before = state(world)?;
    let mut candidate = world
        .get_resource::<RuntimeRenderer>()
        .map_or_else(RestirGiSettings::default, |renderer| {
            renderer.0.restir_gi_settings()
        });
    if let Some(value) = temporal {
        candidate.temporal = value;
    }
    if let Some(value) = spatial_taps {
        candidate.spatial_taps = value;
    }
    if let Some(value) = history_cap {
        candidate.history_cap = value;
    }
    if let Some(value) = confidence {
        candidate.denoise.confidence = value;
    }
    if let Some(value) = confidence_divisor {
        candidate.denoise.confidence_divisor = value;
    }
    if let Some(value) = confidence_passes {
        candidate.denoise.confidence_passes = value;
    }
    candidate
        .validate()
        .map_err(|error| RpcError::invalid_params(format!("{} ({})", error, error.code())))?;
    if let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>()
        && renderer.0.restir_gi_settings() != candidate
    {
        renderer
            .0
            .set_restir_gi_settings(candidate)
            .map_err(|error| RpcError::invalid_params(format!("{} ({})", error, error.code())))?;
    }
    if let Some(enabled) = enabled
        && let Some(mut settings) = world.get_resource_mut::<RenderSettings>()
    {
        settings.profile.restir_gi = enabled;
    }
    if reset_history && let Some(mut renderer) = world.get_resource_mut::<RuntimeRenderer>() {
        renderer.0.reset_restir_gi_history();
    }
    let after = state(world)?;
    Ok(json!({
        "before": before,
        "after": after,
        "note": "applies from the next frame. Request ray queries and shader f16 before \
                 device creation. Otherwise the frame stays on the SDF probe tier and frame.fallback says why. \
                 A preset change turns the switch off; reuse-setting changes reset history once",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::restir_gi::RestirGiFallback;
    use regia_render::{RenderProfilePreset, RuntimeRenderer};

    fn world(preset: RenderProfilePreset) -> World {
        let mut world = World::new();
        world.insert_resource(RenderSettings::from_profile(preset));
        world
    }

    #[test]
    fn it_is_off_in_every_preset_without_losing_preset_identity_when_enabled() {
        for preset in RenderProfilePreset::WITH_OFFLINE {
            let mut w = world(preset);
            let before = report(&w).expect("report");
            assert_eq!(before["enabled"], false, "{preset:?}");
            assert!(before["frame"].is_null());
            let changed = set(&mut w, &json!({ "enabled": true })).expect("enable");
            assert_eq!(changed["after"]["enabled"], true);
            assert_eq!(changed["after"]["preset"], preset.name());
            assert_eq!(w.resource::<RenderSettings>().preset(), Some(preset));
        }
    }

    fn call(world: &mut World, method: &str, params: Value) -> Value {
        crate::dispatch::call_in_process(world, method, params)
            .expect("synchronous method")
            .expect("successful response")
    }

    #[test]
    fn confidence_cost_is_null_until_a_timed_retrace() {
        let mut w = world(RenderProfilePreset::DesktopHigh);
        w.insert_resource(RuntimeRenderer::default());
        let stats = call(&mut w, "render.stats", json!({}));
        let gi = call(&mut w, "render.restir_gi", json!({}));
        assert_eq!(stats["screen"].get("gi_confidence_ms"), Some(&Value::Null));
        assert_eq!(gi["frame"].get("confidence_gpu"), Some(&Value::Null));
    }

    /// Compare both protocol reads with the renderer's last resolved GPU sample.
    #[test]
    fn confidence_cost_tracks_the_live_switch() {
        use regia_render::GiMode;

        let Ok(device) = RenderDevice::headless_with_ray_queries() else {
            return;
        };
        if !device.device.features().contains(
            wgpu::Features::EXPERIMENTAL_RAY_QUERY
                | wgpu::Features::SHADER_F16
                | wgpu::Features::TIMESTAMP_QUERY_INSIDE_PASSES,
        ) {
            eprintln!("confidence timing requires ray queries, shader f16 and in-pass timestamps");
            return;
        }
        let mut w = world(RenderProfilePreset::DesktopHigh);
        // Other tests create devices without ray queries meanwhile; the switch must ask this one.
        w.insert_resource(device.clone());
        // The change log stamps each `render.set_restir_gi` with the app's frame count.
        w.init_resource::<regia_app::Time>();
        let mut scene = regia_test_utils::gi_scenes::color_room();
        (scene.lab.width, scene.lab.height) = (80, 48);
        scene.ddgi.screen_max = [40, 24];
        let mut runtime = RuntimeRenderer::default();
        runtime.0.set_gpu_timing(&device, true);
        runtime.0.set_ddgi_settings(scene.ddgi.clone());
        runtime.0.set_ddgi_enabled(Some(true));
        w.insert_resource(runtime);
        for (patch, enabled) in [
            (json!({"enabled":true, "spatial_taps":2}), false),
            (json!({"confidence":true}), true),
            // A call that leaves the switch out keeps it.
            (json!({"spatial_taps":3}), true),
            (json!({"confidence":false}), false),
        ] {
            call(&mut w, "render.set_restir_gi", patch);
            let mut q = w.resource::<RenderSettings>().quality();
            q.gi = GiMode::Probes;
            q.gi_probes = true;
            q.baked_gi = false;
            q.taau = false;
            q.msaa_samples = 1;
            let frame = scene.lab.as_frame_scene_with_quality(q);
            for _ in 0..3 {
                w.resource_mut::<RuntimeRenderer>()
                    .0
                    .render_offscreen(&device, &frame)
                    .expect("frame");
            }
            let expected = w.resource::<RuntimeRenderer>().0.gpu_timings();
            assert_eq!(expected.gi_confidence_ms().is_some(), enabled);
            let stats = call(&mut w, "render.stats", json!({}));
            let gi = call(&mut w, "render.restir_gi", json!({}));
            assert_eq!(gi["frame"]["active"], true);
            assert_eq!(
                stats["screen"]["gi_confidence_ms"],
                json!(expected.gi_confidence_ms())
            );
            let detail = &gi["frame"]["confidence_gpu"];
            if enabled {
                assert_eq!(detail["ms"], stats["screen"]["gi_confidence_ms"]);
                assert_eq!(detail["sample_id"], expected.sample_id);
                assert_eq!(detail["retrace_ms"], json!(expected.gi_confidence_stages_ms[0]));
                assert_eq!(detail["init_ms"], json!(expected.gi_confidence_stages_ms[1]));
                assert_eq!(
                    detail["filters_ms"],
                    json!(&expected.gi_confidence_stages_ms[2..])
                );
            } else {
                assert_eq!(detail, &Value::Null);
            }
        }
    }

    #[test]
    fn bad_calls_change_nothing() {
        let mut w = world(RenderProfilePreset::DesktopUltra);
        for params in [
            json!({}),
            json!({ "enabled": 1 }),
            json!({ "spatial_taps": 9 }),
            json!({ "history_cap": 0 }),
            json!({ "confidence": 1 }),
            json!({ "confidence_divisor": 1 }),
            json!({ "confidence_divisor": 17 }),
            json!({ "confidence_passes": 7 }),
            json!({ "unknown": true }),
        ] {
            set(&mut w, &params).expect_err("invalid call");
            assert!(!w.resource::<RenderSettings>().profile.restir_gi, "{params}");
        }
        let err = set(&mut w, &json!({ "temporal": false })).expect_err("renderer is required");
        assert_eq!(err.code, RpcError::not_found("", "").code);
        assert!(!w.resource::<RenderSettings>().profile.restir_gi);
    }

    #[test]
    fn renderer_settings_round_trip_and_idempotent_set_does_not_reset() {
        let mut w = world(RenderProfilePreset::DesktopUltra);
        w.insert_resource(RuntimeRenderer::default());
        let changed = set(
            &mut w,
            &json!({ "enabled": true, "temporal": false, "spatial_taps": 2, "history_cap": 12 }),
        )
        .expect("settings");
        assert_eq!(changed["after"]["settings"]["temporal"], false);
        assert_eq!(changed["after"]["settings"]["spatial_taps"], 2);
        assert_eq!(changed["after"]["settings"]["history_cap"], 12.0);
        assert_eq!(changed["after"]["frame"]["resets"], 0);
        let again = set(&mut w, &json!({ "spatial_taps": 2, "history_cap": 12 })).expect("same");
        assert_eq!(again["after"]["frame"]["resets"], 0);
        let reset = set(&mut w, &json!({ "reset_history": true })).expect("reset");
        assert_eq!(reset["after"]["enabled"], true);
    }

    #[test]
    fn history_confidence_is_off_by_default_and_its_settings_round_trip() {
        let mut w = world(RenderProfilePreset::DesktopUltra);
        let err = set(&mut w, &json!({ "confidence_passes": 3 })).expect_err("renderer is required");
        assert_eq!(err.code, RpcError::not_found("", "").code);
        w.insert_resource(RuntimeRenderer::default());
        let before = report(&w).expect("report");
        assert_eq!(before["settings"]["denoise"]["confidence"], false);
        assert_eq!(before["settings"]["denoise"]["confidence_divisor"], 5);
        let changed = set(
            &mut w,
            &json!({ "confidence_divisor": 4, "confidence_passes": 3 }),
        )
        .expect("settings");
        assert_eq!(changed["after"]["settings"]["denoise"]["confidence"], false);
        assert_eq!(changed["after"]["settings"]["denoise"]["confidence_divisor"], 4);
        assert_eq!(changed["after"]["settings"]["denoise"]["confidence_passes"], 3);
        // Turning it off is never refused, whatever the device.
        let off = set(&mut w, &json!({ "confidence": false })).expect("off");
        assert_eq!(off["after"]["settings"]["denoise"]["confidence"], false);
    }

    #[test]
    fn the_confidence_refusal_carries_its_code() {
        let err = confidence_unsupported();
        assert_eq!(err.code, RpcError::invalid_params("").code);
        let data = err.data.as_ref().expect("data");
        assert_eq!(data["error_code"], "gi_confidence_unsupported");
        assert!(err.message.contains("ray queries"), "{}", err.message);
    }

    #[test]
    fn frame_json_names_fallback_history_and_every_work_counter() {
        let work = RestirGiWork {
            rays: 8,
            initial_rays: 1,
            shadow_rays: 2,
            visibility_rays: 5,
            temporal_reused: 3,
            spatial_reused: 4,
            history_rejections: 6,
            validation_rejections: 7,
            initial_hits: 9,
            sky_samples: 10,
            sun_visible: 11,
            probe_lum_sum: 12,
            motion_rejections: 13,
            retrace_rays: 14,
            retrace_samples: 15,
            retrace_changed: 16,
        };
        let report = RestirGiReport {
            requested: true,
            active: false,
            fallback: Some(RestirGiFallback::NoRayQuery),
            frames: 1,
            resets: 2,
            resource_builds: 3,
            bind_group_builds: 4,
            size: (80, 48),
            history_valid: false,
            work: Some(work),
            total_work: work,
            hit_material: regia_render::restir_gi::HitMaterialSource::AverageAlbedo,
            last_error: None,
        };
        let value = frame_json(&report, &RestirGiMemory::default(), &GpuTimings::default());
        assert_eq!(value["path"], "sdf_probes");
        assert_eq!(value["fallback"]["reason"], "no_ray_query");
        assert_eq!(value["history"]["valid"], false);
        assert_eq!(value["size"]["width"], 80);
        for field in [
            "rays",
            "initial_rays",
            "shadow_rays",
            "visibility_rays",
            "temporal_reused",
            "spatial_reused",
            "history_rejections",
            "validation_rejections",
            "initial_hits",
            "sky_samples",
            "sun_visible",
            "probe_lum_sum",
            "motion_rejections",
            "retrace_rays",
            "retrace_samples",
            "retrace_changed",
        ] {
            assert!(value["work"].get(field).is_some(), "{field}");
            assert!(value["total_work"].get(field).is_some(), "total {field}");
        }
        assert_eq!(value["work"]["rays"], 8);
        assert_eq!(value["work"]["motion_rejections"], 13);
        assert_eq!(value["total_work"]["motion_rejections"], 13);
        assert_eq!(value["work"]["retrace_rays"], 14);
        assert_eq!(value["work"]["retrace_changed"], 16);
    }

    #[test]
    fn missing_settings_is_not_found() {
        let w = World::new();
        report(&w).expect_err("no settings");
        let mut w = World::new();
        set(&mut w, &json!({ "enabled": true })).expect_err("no settings");
    }

    #[test]
    fn frame_json_memory_lists_every_allocation_and_exact_sums() {
        use regia_render::restir_gi::{RestirGiAllocation, RestirGiAllocationKind};
        let empty = frame_json(
            &RestirGiReport::default(),
            &RestirGiMemory::default(),
            &GpuTimings::default(),
        );
        assert_eq!(empty["memory"]["total_bytes"], 0);
        assert_eq!(empty["memory"]["allocations"], json!([]));
        let memory = RestirGiMemory::new(vec![
            RestirGiAllocation::new("restir gi params", RestirGiAllocationKind::Buffer, 160, false),
            RestirGiAllocation::new(
                "restir gi reservoir 0",
                RestirGiAllocationKind::Buffer,
                96 * 80 * 48,
                true,
            ),
            RestirGiAllocation::new(
                "restir di depth",
                RestirGiAllocationKind::Texture,
                4 * 80 * 48,
                true,
            ),
        ]);
        let memory = &frame_json(&RestirGiReport::default(), &memory, &GpuTimings::default())["memory"];
        assert_eq!(memory["buffers"], 2);
        assert_eq!(memory["buffer_bytes"], 160 + 96 * 80 * 48);
        assert_eq!(memory["textures"], 1);
        assert_eq!(memory["texture_bytes"], 4 * 80 * 48);
        assert_eq!(memory["per_size_bytes"], 100 * 80 * 48);
        assert_eq!(memory["total_bytes"], 160 + 100 * 80 * 48);
        assert_eq!(
            memory["allocations"][2],
            json!({"label": "restir di depth", "kind": "texture", "bytes": 15360, "per_size": true})
        );
    }
}
