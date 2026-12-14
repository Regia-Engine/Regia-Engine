// SPDX-License-Identifier: MPL-2.0
//! `render.shadow_diagnose` (`book/agents/shadow-diagnostics.md`, ADR-10977): why the sun's
//! shadow looks wrong, as numbers and hint codes. The active profile's cascades are placed on the
//! CPU exactly as the renderer places them, and the receivers and the shadow map's depths come
//! from ray casts into the world's meshes and terrain (`regia_pick::world_pick`)
//! ([`regia_render::shadow_diagnostics`]). The page counts come from the renderer's last frame.

use regia_app::prelude::*;
use regia_core::math::{Ray, Vec3};
use regia_pick::{PickFilter, world_pick};
use regia_platform::{PrimaryWindow, Window};
use regia_render::shadow_diagnostics::{
    MAX_SAMPLES, SceneHit, ShadowDiagCamera, ShadowDiagReport, ShadowDiagScene, ShadowDiagSettings,
    diagnose_sun,
};
use regia_render::{Camera, RenderSettings, RuntimeRenderer};
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

use crate::post_volumes::{error, missing};
use crate::protocol::{self, RpcError};

/// An invalid parameter (`F0002`, reason `invalid_value`).
fn invalid(reason: &str, message: impl Into<String>) -> RpcError {
    error(
        protocol::INVALID_PARAMS,
        "F0002",
        reason,
        message,
        "see book/agents/shadow-diagnostics.md",
    )
}

/// Sampled pixels when the call names no `samples`.
pub const DEFAULT_AGENT_SAMPLES: u32 = 4096;

/// The fields every report keeps when `view` narrows it.
const COMMON_FIELDS: [&str; 9] = [
    "light",
    "samples",
    "stride",
    "receivers",
    "outside_pixels",
    "resolution",
    "hints",
    "preset",
    "view",
];

/// The fields of one shadow view's numbers.
fn view_fields(view: &str) -> &'static [&'static str] {
    match view {
        "shadow_texel_density" => &[
            "texels_per_pixel",
            "undersampled_pct",
            "oversampled_pct",
            "cascades",
        ],
        "shadow_cascade_seams" | "shadow_cascades" => &["seam_pixels", "cascades"],
        "shadow_bias_check" => &[
            "leak_pixels",
            "peter_pan_pixels",
            "acne_pixels",
            "normal_offset_leaks",
            "depth_bias_leaks",
        ],
        "shadow_pages" => &["dirty_pages", "resident_pages", "pages"],
        _ => &["cascades"],
    }
}

/// `report` with only the common fields and `view`'s own.
fn only_view_fields(report: Value, view: &str) -> Value {
    let Value::Object(map) = report else {
        return report;
    };
    let keep = view_fields(view);
    Value::Object(
        map.into_iter()
            .filter(|(k, _)| COMMON_FIELDS.contains(&k.as_str()) || keep.contains(&k.as_str()))
            .collect(),
    )
}

/// The view names `view` takes: the shadow debug views (`render.set_debug_view`).
const SHADOW_VIEWS: [&str; 6] = [
    "shadow_texel_density",
    "shadow_cascade_seams",
    "shadow_bias_check",
    "shadow_pages",
    "shadow_depth",
    "shadow_cascades",
];

/// The world as a [`ShadowDiagScene`]: meshes and terrain through `world_pick`.
struct WorldScene<'w> {
    world: &'w World,
}

impl ShadowDiagScene for WorldScene<'_> {
    fn cast(&self, origin: [f32; 3], dir: [f32; 3], max_t: f32) -> Option<SceneHit> {
        let filter = PickFilter {
            max_distance: max_t,
            ..PickFilter::default()
        };
        let ray = Ray::new(Vec3::from_array(origin), Vec3::from_array(dir));
        world_pick(self.world, ray, &filter)
            .filter(|hit| hit.distance > 0.0)
            .map(|hit| SceneHit {
                t: hit.distance,
                normal: hit.normal.to_array(),
            })
    }
}

fn vec3(params: &Value, field: &str) -> Result<Option<Vec3>, RpcError> {
    let Some(v) = params.get(field).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let a = v
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| invalid("invalid_value", format!("`{field}` must be [x, y, z]")))?;
    let mut out = [0.0f32; 3];
    for (o, x) in out.iter_mut().zip(a) {
        *o = x
            .as_f64()
            .map(|x| x as f32)
            .filter(|x| x.is_finite())
            .ok_or_else(|| invalid("invalid_value", format!("`{field}` must be three finite numbers")))?;
    }
    Ok(Some(Vec3::from_array(out)))
}

fn number(params: &Value, field: &str, lo: f64, hi: f64) -> Result<Option<f32>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|v| v.is_finite() && (lo..=hi).contains(v))
            .map(|v| Some(v as f32))
            .ok_or_else(|| {
                invalid(
                    "invalid_value",
                    format!("`{field}` must be a number in {lo}–{hi}"),
                )
            }),
    }
}

fn integer(params: &Value, field: &str, lo: u64, hi: u64) -> Result<Option<u32>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|v| (lo..=hi).contains(v))
            .map(|v| Some(v as u32))
            .ok_or_else(|| invalid("invalid_value", format!("`{field}` must be an integer {lo}–{hi}"))),
    }
}

/// The top camera's pose and lens: `(eye, forward, fov_y, near, far)`.
fn camera_pose(world: &mut World) -> Option<(Vec3, Vec3, f32, f32, f32)> {
    let mut query = world.query::<(Entity, &Camera)>();
    let (entity, camera) = query
        .iter(world)
        .min_by_key(|(entity, camera)| (std::cmp::Reverse(camera.order), entity.to_bits()))
        .map(|(entity, camera)| (entity, camera.clone()))?;
    let (eye, rotation) = match (
        world.get::<GlobalTransform>(entity),
        world.get::<Transform>(entity),
    ) {
        (Some(global), _) => {
            let (_, rotation, translation) = global.0.to_scale_rotation_translation();
            (translation, rotation)
        }
        (None, Some(local)) => (local.translation, local.rotation),
        (None, None) => return None,
    };
    Some((eye, rotation * Vec3::NEG_Z, camera.fov_y, camera.near, camera.far))
}

fn window_size(world: &mut World) -> Option<(u32, u32)> {
    let mut query = world.query_filtered::<&Window, With<PrimaryWindow>>();
    let (w, h) = query.iter(world).next()?.physical_size;
    (w > 0 && h > 0).then_some((w, h))
}

fn percentiles(p: regia_render::shadow_diagnostics::Percentiles) -> Value {
    json!({ "p5": p.p5, "p50": p.p50, "p95": p.p95 })
}

fn report_json(report: &ShadowDiagReport) -> Value {
    json!({
        "light": "sun",
        "samples": report.samples,
        "stride": report.stride,
        "receivers": report.receivers,
        "outside_pixels": report.outside_pixels,
        "resolution": report.resolution,
        "texels_per_pixel": percentiles(report.texels_per_pixel),
        "undersampled_pct": report.undersampled_pct,
        "oversampled_pct": report.oversampled_pct,
        "seam_pixels": report.seam_pixels,
        "leak_pixels": report.leak_pixels,
        "peter_pan_pixels": report.peter_pan_pixels,
        "acne_pixels": report.acne_pixels,
        "normal_offset_leaks": report.normal_offset_leaks,
        "depth_bias_leaks": report.depth_bias_leaks,
        "cascades": report.cascades.iter().map(|c| json!({
            "cascade": c.cascade,
            "split_m": c.split_m,
            "texel_m": c.texel_m,
            "pixels": c.pixels,
            "texels_per_pixel": percentiles(c.texels_per_pixel),
        })).collect::<Vec<_>>(),
        "hints": report.hints.iter().map(|h| h.code()).collect::<Vec<_>>(),
    })
}

/// `render.shadow_diagnose { view?, light?, eye?, target?, sun?, fov_y_deg?, width?, height?,
/// near?, far?, samples?, blend_band?, depth_bias_texels?, normal_offset_texels?, receiver_plane? }`:
/// the sun shadow's numbers ([`regia_render::shadow_diagnostics::diagnose_sun`]) for the top
/// camera (or `eye`/`target`), plus the renderer's last-frame page counts. `view` narrows the report
/// to that shadow view's numbers (switch the frame to it with `render.set_debug_view`). The bias and
/// band parameters are what-ifs: nothing is changed.
pub fn shadow_diagnose(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_null() && !params.is_object() {
        return Err(invalid("invalid_value", "params must be an object"));
    }
    match params.get("light").filter(|v| !v.is_null()) {
        None => {}
        Some(v) if v.as_str() == Some("sun") => {}
        Some(v) => {
            return Err(error(
                protocol::INVALID_PARAMS,
                "F0002",
                "shadow_light_unsupported",
                format!("`light` {v} is not diagnosed yet: only \"sun\""),
                "see book/agents/shadow-diagnostics.md (local-light atlas tiles are phase B)",
            ));
        }
    }
    let view = match params.get("view").filter(|v| !v.is_null()) {
        None => None,
        Some(v) => {
            let name = v.as_str().filter(|n| SHADOW_VIEWS.contains(n)).ok_or_else(|| {
                error(
                    protocol::INVALID_PARAMS,
                    "F0002",
                    "shadow_view_unknown",
                    format!("`view` must be one of {}", SHADOW_VIEWS.join(", ")),
                    "see book/agents/shadow-diagnostics.md",
                )
            })?;
            Some(name)
        }
    };

    let pose = camera_pose(world);
    let eye = match vec3(params, "eye")? {
        Some(eye) => eye,
        None => pose.map(|p| p.0).ok_or_else(|| {
            missing(
                "shadow_no_camera",
                "no camera and no `eye`",
                "spawn a Camera with a Transform, or pass `eye` and `target`",
            )
        })?,
    };
    let forward = match vec3(params, "target")? {
        Some(target) => target - eye,
        None => match pose {
            Some(p) if params.get("eye").is_none_or(Value::is_null) => p.1,
            _ => {
                return Err(invalid("invalid_value", "pass `target` with `eye`"));
            }
        },
    };
    if !forward.length_squared().is_finite() || forward.length_squared() < 1.0e-8 {
        return Err(invalid("invalid_value", "`target` must differ from `eye`"));
    }
    let fov_y = match number(params, "fov_y_deg", 1.0, 179.0)? {
        Some(deg) => deg.to_radians(),
        None => pose.map_or(60f32.to_radians(), |p| p.2),
    };
    let near = number(params, "near", 0.001, 1000.0)?.unwrap_or_else(|| pose.map_or(0.1, |p| p.3.max(0.001)));
    let far = number(params, "far", 0.01, 1.0e7)?.unwrap_or_else(|| pose.map_or(2000.0, |p| p.4));
    if far <= near {
        return Err(invalid("invalid_value", "`far` must be greater than `near`"));
    }
    let window = window_size(world).unwrap_or((1920, 1080));
    let width = integer(params, "width", 16, 16_384)?.unwrap_or(window.0);
    let height = integer(params, "height", 16, 16_384)?.unwrap_or(window.1);

    let sun = match vec3(params, "sun")? {
        Some(sun) => sun,
        None => regia_render::lights_views::frame_directional_lights(world)
            .into_iter()
            .find(|light| light.cast_shadows)
            .map(|light| Vec3::from_array(light.direction))
            .ok_or_else(|| {
                missing(
                    "shadow_no_sun",
                    "no shadow-casting directional light and no `sun`",
                    "spawn a DirectionalLight with cast_shadows, or pass `sun` (its travel direction)",
                )
            })?,
    };
    if !sun.length_squared().is_finite() || sun.length_squared() < 1.0e-8 {
        return Err(invalid(
            "invalid_value",
            "`sun` must be a finite, non-zero direction",
        ));
    }

    let defaults = ShadowDiagSettings::default();
    let receiver_plane = match params.get("receiver_plane").filter(|v| !v.is_null()) {
        None => defaults.receiver_plane,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| invalid("invalid_value", "`receiver_plane` must be a boolean"))?,
    };
    let settings = ShadowDiagSettings {
        blend_band: number(params, "blend_band", 0.0, 1.0)?.unwrap_or(defaults.blend_band),
        depth_bias_texels: number(params, "depth_bias_texels", 0.0, 10_000.0)?,
        normal_offset_texels: number(params, "normal_offset_texels", 0.0, 10_000.0)?,
        receiver_plane,
        samples: integer(params, "samples", 1, u64::from(MAX_SAMPLES))?.unwrap_or(DEFAULT_AGENT_SAMPLES),
    };
    let quality = world
        .get_resource::<RenderSettings>()
        .ok_or_else(|| {
            RpcError::not_found(
                "no RenderSettings resource in this app",
                "add regia_render's RenderPlugin (it inserts RenderSettings)",
            )
        })?
        .quality();
    let camera = ShadowDiagCamera {
        eye: eye.to_array(),
        forward: forward.normalize().to_array(),
        fov_y,
        width,
        height,
        near,
        far,
    };
    let report = diagnose_sun(
        &WorldScene { world: &*world },
        &camera,
        sun.normalize().to_array(),
        &quality,
        &settings,
    );
    let mut out = report_json(&report);

    // Pages: the renderer's last frame (null without a runtime renderer).
    let pages = world.get_resource::<RuntimeRenderer>().map(|r| {
        let shadow = r.0.shadow_cache_report();
        let per_axis = regia_render::shadow_diagnostics::SUN_PAGES_PER_AXIS;
        let resident = if quality.paged_sun_shadows {
            per_axis * per_axis * quality.csm_cascade_count.clamp(1, 4)
        } else {
            0
        };
        let dirty = shadow.dirty_pages.len() as u32;
        json!({
            "paged": quality.paged_sun_shadows,
            "resident_pages": resident,
            "dirty_pages": dirty,
            "cached_pages": resident.saturating_sub(dirty),
            "cascades_skipped": shadow.cascades_skipped,
            "atlas_tiles_drawn": shadow.atlas_tiles_drawn,
        })
    });
    if let Some(obj) = out.as_object_mut() {
        obj.insert(
            "dirty_pages".into(),
            pages.as_ref().map_or(Value::Null, |p| p["dirty_pages"].clone()),
        );
        obj.insert(
            "resident_pages".into(),
            pages
                .as_ref()
                .map_or(Value::Null, |p| p["resident_pages"].clone()),
        );
        obj.insert("pages".into(), pages.unwrap_or(Value::Null));
        obj.insert(
            "preset".into(),
            json!(
                world
                    .resource::<RenderSettings>()
                    .preset()
                    .map(|p| format!("{p:?}"))
            ),
        );
        obj.insert("view".into(), json!(view));
    }
    if let Some(name) = view {
        out = only_view_fields(out, name);
    }
    Ok(json!({ "lights": [out] }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::glam::Affine3A;
    use regia_render::{CpuMesh, LabMaterial, MeshRenderer, RenderProfilePreset, box_mesh};
    use std::sync::Arc;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(RenderSettings::from_profile(RenderProfilePreset::DesktopHigh));
        world
    }

    /// A 100 m slab whose top is at y = 0.
    fn ground(world: &mut World) {
        let (vertices, indices) = box_mesh([100.0, 0.1, 100.0]);
        world.spawn((
            MeshRenderer::new(
                Arc::new(CpuMesh { vertices, indices }),
                Arc::new(LabMaterial::default()),
            ),
            GlobalTransform(Affine3A::from_translation(Vec3::new(0.0, -0.1, 0.0))),
        ));
    }

    #[test]
    fn the_sun_and_camera_come_from_params() {
        let mut w = world();
        ground(&mut w);
        let out = shadow_diagnose(
            &mut w,
            &json!({ "eye": [0.0, 2.0, 0.0], "target": [0.0, 0.0, -4.0], "sun": [0.3, -1.0, 0.2],
                     "width": 320, "height": 180, "samples": 900 }),
        )
        .expect("report");
        let sun = &out["lights"][0];
        assert_eq!(sun["light"], json!("sun"));
        assert!(sun["receivers"].as_u64().expect("receivers") > 0, "{sun}");
        assert!(
            sun["texels_per_pixel"]["p50"].as_f64().expect("p50") > 0.0,
            "{sun}"
        );
        assert!(sun["hints"].is_array());
        assert!(sun["dirty_pages"].is_null(), "no runtime renderer: {sun}");
    }

    #[test]
    fn scene_defaults_match_an_explicit_top_camera_and_sun() {
        let mut w = world();
        ground(&mut w);
        let eye = Vec3::new(0.0, 2.0, 0.0);
        let rotation = regia_core::glam::Quat::IDENTITY;
        let forward = rotation * Vec3::NEG_Z;
        let camera = Camera {
            order: 10,
            fov_y: std::f32::consts::FRAC_PI_2,
            near: 0.2,
            far: 100.0,
            ..Camera::default()
        };
        w.spawn((Camera::default(), Transform::default()));
        // A bare World does not run transform propagation: provide the extracted pose too.
        w.spawn((
            camera.clone(),
            Transform {
                translation: eye,
                rotation,
                ..Transform::default()
            },
            GlobalTransform(Affine3A::from_translation(eye)),
        ));
        let sun = regia_render::DirectionalLight::default();
        w.spawn(sun.clone());
        let defaults = shadow_diagnose(&mut w, &json!({ "width": 64, "height": 36, "samples": 64 }))
            .expect("scene defaults");
        let explicit = shadow_diagnose(
            &mut w,
            &json!({
                "eye": eye.to_array(), "target": (eye + forward).to_array(),
                "sun": sun.direction, "fov_y_deg": camera.fov_y.to_degrees(),
                "near": camera.near, "far": camera.far,
                "width": 64, "height": 36, "samples": 64
            }),
        )
        .expect("explicit camera and sun");
        assert_eq!(defaults, explicit);
        assert!(defaults["lights"][0]["receivers"].as_u64().expect("receivers") > 0);
    }

    #[test]
    fn bad_params_are_refused_with_codes() {
        let mut w = world();
        let reason = |e: RpcError| e.data.expect("data")["reason"].clone();
        let err = shadow_diagnose(&mut w, &json!({ "light": "spot:3" })).expect_err("light");
        assert_eq!(reason(err), json!("shadow_light_unsupported"));
        let err = shadow_diagnose(&mut w, &json!({ "view": "plasma" })).expect_err("view");
        assert_eq!(reason(err), json!("shadow_view_unknown"));
        let err = shadow_diagnose(&mut w, &json!({})).expect_err("camera");
        assert_eq!(reason(err), json!("shadow_no_camera"));
        let err = shadow_diagnose(
            &mut w,
            &json!({ "eye": [0.0, 1.0, 0.0], "target": [0.0, 0.0, -1.0] }),
        )
        .expect_err("sun");
        assert_eq!(reason(err), json!("shadow_no_sun"));
        assert!(shadow_diagnose(&mut w, &json!({ "eye": [0.0, 1.0, 0.0] })).is_err());
        assert!(shadow_diagnose(&mut w, &json!({ "blend_band": 2.0 })).is_err());
    }

    #[test]
    fn malformed_parameters_reach_validation_with_a_valid_camera_and_sun() {
        let mut w = world();
        let valid = json!({
            "eye": [0.0, 2.0, 0.0], "target": [0.0, 0.0, -4.0],
            "sun": [0.3, -1.0, 0.2], "width": 64, "height": 36, "samples": 1
        });
        assert!(shadow_diagnose(&mut w, &valid).is_ok());
        for (field, value) in [
            ("eye", json!([0.0, 1.0])),
            ("target", json!([0.0, 2.0, 0.0])),
            ("sun", json!([0.0, 0.0, 0.0])),
            ("sun", json!([1.0e100, -1.0, 0.0])),
            ("fov_y_deg", json!(180)),
            ("near", json!(0)),
            ("far", json!(0.01)),
            ("width", json!(15)),
            ("height", json!(16_385)),
            ("samples", json!(0)),
            ("samples", json!(65_537)),
            ("samples", json!(1.5)),
            ("blend_band", json!(2.0)),
            ("depth_bias_texels", json!(-1)),
            ("normal_offset_texels", json!("large")),
            ("receiver_plane", json!(1)),
        ] {
            let mut params = valid.clone();
            params[field] = value;
            let err = shadow_diagnose(&mut w, &params).expect_err(field);
            assert_eq!(err.code, protocol::INVALID_PARAMS, "{field}: {err:?}");
            let data = err.data.expect("error data");
            assert_eq!(data["reason"], "invalid_value", "{field}: {data}");
        }
    }

    #[test]
    fn every_view_returns_its_fields_without_changing_render_settings() {
        let mut w = world();
        ground(&mut w);
        let before = w.resource::<RenderSettings>().quality();
        for view in SHADOW_VIEWS {
            let params = json!({
                "view": view, "eye": [0.0, 2.0, 0.0], "target": [0.0, 0.0, -4.0],
                "sun": [0.3, -1.0, 0.2], "width": 64, "height": 36, "samples": 1,
                "blend_band": 0.0, "depth_bias_texels": 0.0,
                "normal_offset_texels": 0.0, "receiver_plane": false
            });
            let out = shadow_diagnose(&mut w, &params).expect("view report");
            let report = &out["lights"][0];
            assert_eq!(report["view"], view);
            for field in COMMON_FIELDS.iter().chain(view_fields(view)) {
                assert!(report.get(*field).is_some(), "{view} missing {field}: {report}");
            }
            assert_eq!(w.resource::<RenderSettings>().quality(), before);
        }
    }

    #[test]
    fn a_view_narrows_the_report_to_its_numbers() {
        let mut w = world();
        ground(&mut w);
        let out = shadow_diagnose(
            &mut w,
            &json!({ "view": "shadow_bias_check", "eye": [0.0, 2.0, 0.0], "target": [0.0, 0.0, -4.0],
                     "sun": [0.3, -1.0, 0.2], "width": 64, "height": 36, "samples": 64 }),
        )
        .expect("report");
        let sun = &out["lights"][0];
        assert_eq!(sun["view"], json!("shadow_bias_check"));
        assert!(
            sun.get("acne_pixels").is_some() && sun.get("leak_pixels").is_some(),
            "{sun}"
        );
        assert!(
            sun.get("texels_per_pixel").is_none() && sun.get("seam_pixels").is_none(),
            "{sun}"
        );
        assert!(sun.get("hints").is_some());
    }
}
