// SPDX-License-Identifier: MPL-2.0
//! `render.weather_volumes`: every [`WeatherVolume`], its weight at the eye (the active window
//! camera, a pinned [`WeatherVolumeProbe::eye`], or `point`), the volumes that reach the eye in
//! blend order, and the weather there next to the global one (ADR-14625, book
//! `agents/weather.md`).
//!
//! Without `point` the answer is what the renderer uses: the eye, the contributing volumes and
//! their weights the last update's [`regia_vfx::weather::blend_weather_volumes`] sampled (kept in
//! the [`WeatherVolumeProbe`]), and `local` is [`Weather::current`] (ADR-14789). A camera or a
//! volume moved since that update shows in `weight_here`, measured now at the sampled eye, and in
//! the weather from the next update on. With `point` every value is measured now at that point.

use regia_ecs::prelude::*;
use regia_render::{Camera, RenderTarget};
use regia_scene::GlobalTransform;
use regia_vfx::weather::{
    WeatherVolume, WeatherVolumeProbe, WeatherVolumeShape, WeatherVolumeShare, blend_weather_states,
};
use regia_vfx::{Weather, WeatherState};
use serde_json::{Value, json};

use crate::post_volumes::{check_fields, object};
use crate::protocol::RpcError;

fn state_json(state: &WeatherState) -> Value {
    json!({
        "coverage": state.coverage,
        "cloud_type": state.cloud_type,
        "density": state.density,
        "wind_m_per_s": state.wind_m_per_s,
        "precipitation": state.precipitation,
        "genus": state.genus.map(|g| g.name()),
        "temperature_c": state.temperature_c,
        "precipitation_kind": state.precipitation_kind.name(),
        "gustiness": state.gustiness,
    })
}

fn shape_json(shape: &WeatherVolumeShape) -> Value {
    match shape {
        WeatherVolumeShape::Box { half_extents } => json!({ "kind": "box", "half_extents": half_extents }),
        WeatherVolumeShape::Sphere { radius } => json!({ "kind": "sphere", "radius": radius }),
        WeatherVolumeShape::Unbound => json!({ "kind": "unbound" }),
    }
}

fn point_param(value: &Value) -> Result<[f32; 3], RpcError> {
    let bad = || RpcError::invalid_params("`point` must be [x, y, z], three finite numbers");
    let items = value.as_array().filter(|a| a.len() == 3).ok_or_else(bad)?;
    let mut out = [0.0f32; 3];
    for (slot, item) in out.iter_mut().zip(items) {
        *slot = item.as_f64().filter(|v| v.is_finite()).ok_or_else(bad)? as f32;
    }
    Ok(out)
}

/// The eye [`regia_vfx::weather::blend_weather_volumes`] samples: a pinned probe eye, else the
/// window camera with the lowest `order` (ties: the lowest entity).
fn system_eye(world: &mut World) -> (Option<[f32; 3]>, &'static str) {
    if let Some(eye) = world.get_resource::<WeatherVolumeProbe>().and_then(|p| p.eye) {
        return (Some(eye), "probe");
    }
    let mut query = world.query::<(Entity, &Camera, &GlobalTransform)>();
    let eye = query
        .iter(world)
        .filter(|(_, camera, _)| matches!(camera.target, RenderTarget::Window))
        .min_by_key(|(entity, camera, _)| (camera.order, *entity))
        .map(|(_, _, world_from_local)| world_from_local.0.translation.to_array());
    (eye, if eye.is_some() { "camera" } else { "none" })
}

/// What the last update's volume blend sampled.
struct LastSample {
    /// The sampled eye.
    eye: [f32; 3],
    /// `probe` when the eye is the pinned probe eye, else `camera`.
    source: &'static str,
    /// The volumes that reached the eye with their weights, in blend order.
    reached: Vec<(Entity, f32)>,
}

/// The last update's sample; `None` without a [`WeatherVolumeProbe`] or before the first sample.
fn last_sample(world: &World) -> Option<LastSample> {
    let probe = world.get_resource::<WeatherVolumeProbe>()?;
    let eye = probe.sampled_eye?;
    let source = if probe.eye == Some(eye) { "probe" } else { "camera" };
    Some(LastSample {
        eye,
        source,
        reached: probe.reached.clone(),
    })
}

/// `render.weather_volumes { point? }`: see the module docs. Read-only: sampling a `point`
/// changes nothing.
#[doc(hidden)]
pub fn weather_volumes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let map = object(params)?;
    check_fields(map, &["point"])?;
    let point = match map.get("point") {
        None | Some(Value::Null) => None,
        Some(value) => Some(point_param(value)?),
    };
    let sample = if point.is_none() { last_sample(world) } else { None };
    let (eye, source) = match (point, &sample) {
        (Some(point), _) => (Some(point), "point"),
        (None, Some(sample)) => (Some(sample.eye), sample.source),
        (None, None) => system_eye(world),
    };

    let mut query = world.query::<(Entity, &WeatherVolume, &GlobalTransform)>();
    let mut rows: Vec<(Entity, WeatherVolume, f32)> = query
        .iter(world)
        .map(|(entity, volume, world_from_local)| {
            let weight = eye.map_or(0.0, |eye| volume.weight_at(world_from_local, eye));
            (entity, *volume, weight)
        })
        .collect();
    rows.sort_by_key(|(entity, _, _)| *entity);

    let volumes: Vec<Value> = rows
        .iter()
        .map(|(entity, volume, weight)| {
            json!({
                "entity": entity.to_bits(),
                "enabled": volume.enabled,
                "shape": shape_json(&volume.shape),
                "blend_m": volume.blend_m,
                "priority": volume.priority,
                "weight_here": weight,
                "state": state_json(&volume.state),
            })
        })
        .collect();
    let mut reaching: Vec<&(Entity, WeatherVolume, f32)> = rows
        .iter()
        .filter(|(_, _, weight)| weight.is_finite() && *weight > 0.0)
        .collect();
    reaching.sort_by_key(|(entity, volume, _)| (volume.priority, *entity));
    let contributing: Vec<Value> = match &sample {
        Some(sample) => sample
            .reached
            .iter()
            .map(|(entity, weight)| {
                let priority = world.get::<WeatherVolume>(*entity).map(|v| v.priority);
                json!({ "entity": entity.to_bits(), "priority": priority, "weight": weight })
            })
            .collect(),
        None => reaching
            .iter()
            .map(|(entity, volume, weight)| {
                json!({ "entity": entity.to_bits(), "priority": volume.priority, "weight": weight })
            })
            .collect(),
    };
    let shares: Vec<WeatherVolumeShare> = reaching
        .iter()
        .map(|(_, volume, weight)| WeatherVolumeShare {
            state: volume.state,
            weight: *weight,
            priority: volume.priority,
        })
        .collect();
    let (global, local) = match world.get_resource::<Weather>() {
        Some(weather) => {
            let global = weather.global_current();
            let local = if point.is_some() {
                blend_weather_states(global, &shares)
            } else {
                weather.current()
            };
            (state_json(&global), state_json(&local))
        }
        None => (Value::Null, Value::Null),
    };
    Ok(json!({
        "active": world.get_resource::<Weather>().is_some(),
        "eye": eye,
        "eye_source": source,
        "volumes": volumes,
        "contributing": contributing,
        "global": global,
        "local": local,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_core::math::Vec3;
    use regia_scene::Transform;

    fn at(x: f32) -> GlobalTransform {
        GlobalTransform::IDENTITY.mul_transform(&Transform::from_translation(Vec3::new(x, 0.0, 0.0)))
    }

    #[test]
    fn reports_weights_blend_order_and_the_local_weather() {
        let mut world = World::new();
        world.insert_resource(Weather::new(WeatherState::FAIR));
        let low = world
            .spawn((
                WeatherVolume {
                    shape: WeatherVolumeShape::Unbound,
                    state: WeatherState::CLOUDY,
                    priority: 0,
                    ..WeatherVolume::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let high = world
            .spawn((
                WeatherVolume {
                    shape: WeatherVolumeShape::Sphere { radius: 10.0 },
                    blend_m: 4.0,
                    state: WeatherState::STORM,
                    priority: 3,
                    ..WeatherVolume::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        world.spawn((Camera::default(), at(8.0)));

        let got = weather_volumes(&mut world, &Value::Null).expect("camera eye");
        assert_eq!(got["eye_source"], "camera");
        assert_eq!(got["active"], true);
        let contributing = got["contributing"].as_array().expect("contributing");
        assert_eq!(contributing.len(), 2);
        assert_eq!(contributing[0]["entity"], low.to_bits());
        assert_eq!(contributing[1]["entity"], high.to_bits());
        let w = contributing[1]["weight"].as_f64().expect("weight");
        assert!((w - 0.5).abs() < 1e-6, "2 m into a 4 m band: {w}");
        assert_eq!(
            got["global"]["coverage"].as_f64(),
            Some(f64::from(WeatherState::FAIR.coverage))
        );

        let got = weather_volumes(&mut world, &json!({ "point": [0.0, 0.0, 0.0] })).expect("point");
        assert_eq!(got["eye_source"], "point");
        let storm = WeatherState::STORM.sanitized();
        assert_eq!(got["local"]["coverage"].as_f64(), Some(f64::from(storm.coverage)));

        let got = weather_volumes(&mut world, &json!({ "point": [50.0, 0.0, 0.0] })).expect("far");
        let cloudy = WeatherState::CLOUDY.sanitized();
        assert_eq!(
            got["local"]["coverage"].as_f64(),
            Some(f64::from(cloudy.coverage)),
            "only the unbound one"
        );
    }

    #[test]
    fn without_a_point_it_reports_what_the_renderer_uses() {
        use regia_ecs::ecs::system::RunSystemOnce;
        use regia_vfx::weather::blend_weather_volumes;

        let mut world = World::new();
        world.insert_resource(Weather::new(WeatherState::FAIR));
        world.insert_resource(WeatherVolumeProbe::default());
        let storm = world
            .spawn((
                WeatherVolume {
                    shape: WeatherVolumeShape::Sphere { radius: 10.0 },
                    blend_m: 4.0,
                    state: WeatherState::STORM,
                    ..WeatherVolume::default()
                },
                GlobalTransform::IDENTITY,
            ))
            .id();
        let camera = world.spawn((Camera::default(), at(0.0))).id();
        world
            .run_system_once(blend_weather_volumes)
            .expect("volume blend runs");
        // The camera leaves the storm after the update: the renderer keeps the storm until the
        // next one, and so does the answer.
        *world.get_mut::<GlobalTransform>(camera).expect("camera") = at(50.0);
        let renderer = world.resource::<Weather>().current();
        assert_eq!(renderer, WeatherState::STORM.sanitized());

        let got = weather_volumes(&mut world, &Value::Null).expect("sampled");
        assert_eq!(got["local"], state_json(&renderer));
        assert_eq!(got["eye"], json!([0.0, 0.0, 0.0]));
        assert_eq!(got["eye_source"], "camera");
        let contributing = got["contributing"].as_array().expect("contributing");
        assert_eq!(contributing.len(), 1);
        assert_eq!(contributing[0]["entity"], storm.to_bits());
        assert_eq!(contributing[0]["priority"], 0);
        assert_eq!(contributing[0]["weight"], 1.0);

        world
            .run_system_once(blend_weather_volumes)
            .expect("volume blend runs");
        let got = weather_volumes(&mut world, &Value::Null).expect("sampled");
        let weather = world.resource::<Weather>();
        assert_eq!(weather.current(), weather.global_current());
        assert_eq!(got["local"], state_json(&weather.global_current()));
        assert_eq!(got["eye"], json!([50.0, 0.0, 0.0]));
        assert_eq!(got["contributing"], json!([]));

        world.resource_mut::<WeatherVolumeProbe>().eye = Some([0.0, 0.0, 0.0]);
        world
            .run_system_once(blend_weather_volumes)
            .expect("volume blend runs");
        let got = weather_volumes(&mut world, &Value::Null).expect("pinned");
        assert_eq!(got["eye_source"], "probe");
        assert_eq!(got["local"], state_json(&world.resource::<Weather>().current()));
    }

    #[test]
    fn bad_params_answer_f0002() {
        let mut world = World::new();
        for params in [
            json!({ "point": [1.0, 2.0] }),
            json!({ "point": "x" }),
            json!({ "eye": [0, 0, 0] }),
        ] {
            let err = weather_volumes(&mut world, &params).expect_err("bad params");
            let code = err
                .data
                .as_ref()
                .and_then(|d| d["code"].as_str().map(str::to_owned));
            assert_eq!(code.as_deref(), Some("F0002"), "{params}");
        }
        let got = weather_volumes(&mut world, &json!({})).expect("empty world");
        assert_eq!(got["active"], false);
        assert_eq!(got["eye"], Value::Null);
        assert_eq!(got["eye_source"], "none");
        assert_eq!(got["local"], Value::Null);
    }
}
