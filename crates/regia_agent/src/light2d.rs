// SPDX-License-Identifier: MPL-2.0
//! `light2d.list`, `light2d.get`, and `light2d.occluders` (spec 86 § 16.6).
//!
//! A point light and a spot light on the same entity are reported as the spot. `visible` is the
//! light that survived the view cull and the platform cap. `dropped` is the last extracted
//! frame's cap count.

use std::collections::BTreeSet;
use std::sync::Arc;

use regia_2d::light::{
    AmbientLight2d, Light2dCamera, LightCandidate, LightKind, Occluder2d, PointLight2d, SpotLight2d,
    runtime_light_cap, select_lights, spot_direction, world_xy,
};
use regia_2d::light_shadow::{
    OccluderCache, OccluderPolygonError, OccluderSegment, TileOccluderChunk, entity_affine,
    occluder_segments, segment_intersects_rect,
};
use regia_2d::{OrthoCamera, SpriteAssets, SpritePass, TileMap, View2d};
use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_scene::{GlobalTransform, Transform};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

fn bad(message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "light2d_bad_params",
        message,
        "light2d.list takes an optional integer limit; light2d.get takes an entity id",
    )
}

fn not_light(entity: u64) -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "light2d_not_light",
        format!("entity {entity} is not a point or spot light"),
        "list lights with light2d.list",
    )
}

fn bad_polygon(err: &OccluderPolygonError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "occluder_bad_polygon",
        err.to_string(),
        "an Occluder2d polygon needs 2..=4096 finite [x, y] points",
    )
}

fn optional_entity_param(params: &Value) -> Result<Option<Entity>, RpcError> {
    let Some(value) = params.get("entity").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(bits) = value.as_u64() else {
        return Err(bad("`entity` must be an entity id"));
    };
    Entity::try_from_bits(bits)
        .map(Some)
        .ok_or_else(|| bad(format!("{bits} is not an entity id")))
}

fn optional_rect_param(params: &Value) -> Result<Option<[f32; 4]>, RpcError> {
    let Some(value) = params.get("rect").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(arr) = value.as_array() else {
        return Err(bad("`rect` must be [min_x, min_y, max_x, max_y]"));
    };
    if arr.len() != 4 {
        return Err(bad("`rect` must have 4 numbers [min_x, min_y, max_x, max_y]"));
    }
    let mut out = [0.0_f32; 4];
    for (slot, item) in out.iter_mut().zip(arr.iter()) {
        let Some(num) = item.as_f64() else {
            return Err(bad("`rect` entries must be finite numbers"));
        };
        let v = num as f32;
        if !v.is_finite() {
            return Err(bad("`rect` entries must be finite numbers"));
        }
        *slot = v;
    }
    if out[0] > out[2] || out[1] > out[3] {
        return Err(bad("`rect` must satisfy min_x <= max_x and min_y <= max_y"));
    }
    Ok(Some(out))
}

fn segment_json(seg: &OccluderSegment) -> Value {
    json!({
        "a": seg.a,
        "b": seg.b,
        "self_lit": seg.back_face_only,
        "layers": seg.layers,
    })
}

/// `limit` absent is 500. A non-integer, a negative, or a value that does not fit is
/// `light2d_bad_params`. Zero is an empty page.
fn list_limit(params: &Value) -> Result<usize, RpcError> {
    let Some(value) = params.get("limit").filter(|value| !value.is_null()) else {
        return Ok(500);
    };
    let Some(limit) = value.as_u64() else {
        return Err(bad("`limit` must be a non-negative integer"));
    };
    usize::try_from(limit).map_err(|_| bad("`limit` is too large"))
}

fn entity_param(params: &Value) -> Result<Entity, RpcError> {
    let Some(value) = params.get("entity").filter(|value| !value.is_null()) else {
        return Err(bad("`entity` (an entity id) is required"));
    };
    let Some(bits) = value.as_u64() else {
        return Err(bad("`entity` must be an entity id"));
    };
    Entity::try_from_bits(bits).ok_or_else(|| bad(format!("{bits} is not an entity id")))
}

fn light_view(world: &World) -> regia_2d::camera::Rect2 {
    let nominal = Vec2::new(1920.0, 1080.0);
    if let Some(pass) = world.get_resource::<SpritePass>() {
        let state = pass.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let size = state
            .last_window
            .map(|window| Vec2::new(window.x as f32, window.y as f32))
            .unwrap_or(nominal);
        return state.settings.camera.visible_rect(size);
    }
    world
        .get_resource::<View2d>()
        .map(|view| view.camera.visible_rect(nominal))
        .unwrap_or_else(|| OrthoCamera::default().visible_rect(nominal))
}

fn winning_ambient(world: &World) -> AmbientLight2d {
    let resource = world
        .get_resource::<AmbientLight2d>()
        .copied()
        .unwrap_or_default();
    let camera = world.get_resource::<Light2dCamera>().and_then(|camera| camera.0);
    camera
        .and_then(|entity| world.get::<AmbientLight2d>(entity).copied())
        .unwrap_or(resource)
}

fn point_candidate(entity: Entity, light: &PointLight2d, world: &World) -> LightCandidate {
    let global = world.get::<GlobalTransform>(entity);
    let local = world.get::<Transform>(entity);
    LightCandidate {
        entity,
        kind: LightKind::Point,
        position: world_xy(global, local),
        color: light.color,
        intensity: light.intensity,
        radius: light.radius,
        falloff: light.falloff,
        height: light.height,
        shadows: light.shadows,
        layers: light.layers,
        direction: [1.0, 0.0],
        inner_angle: 0.0,
        outer_angle: 0.0,
    }
}

fn spot_candidate(entity: Entity, light: &SpotLight2d, world: &World) -> LightCandidate {
    let global = world.get::<GlobalTransform>(entity);
    let local = world.get::<Transform>(entity);
    LightCandidate {
        entity,
        kind: LightKind::Spot,
        position: world_xy(global, local),
        color: light.color,
        intensity: light.intensity,
        radius: light.radius,
        falloff: light.falloff,
        height: light.height,
        shadows: light.shadows,
        layers: light.layers,
        direction: spot_direction(global, local),
        inner_angle: light.inner_angle,
        outer_angle: light.outer_angle,
    }
}

fn gather(world: &mut World) -> Vec<LightCandidate> {
    let point_rows: Vec<(Entity, PointLight2d)> = world
        .query_filtered::<(Entity, &PointLight2d), Without<SpotLight2d>>()
        .iter(world)
        .map(|(entity, light)| (entity, *light))
        .collect();
    let spot_rows: Vec<(Entity, SpotLight2d)> = world
        .query::<(Entity, &SpotLight2d)>()
        .iter(world)
        .map(|(entity, light)| (entity, *light))
        .collect();
    let mut lights = Vec::with_capacity(point_rows.len() + spot_rows.len());
    for (entity, light) in point_rows {
        lights.push(point_candidate(entity, &light, world));
    }
    for (entity, light) in spot_rows {
        lights.push(spot_candidate(entity, &light, world));
    }
    lights.sort_by_key(|light| light.entity.to_bits());
    lights
}

fn visible_ids(world: &World, lights: &[LightCandidate]) -> BTreeSet<u64> {
    let view = light_view(world);
    let (kept, _) = select_lights(lights, &view, runtime_light_cap());
    kept.into_iter().map(|light| light.entity.to_bits()).collect()
}

fn kind_name(kind: LightKind) -> &'static str {
    match kind {
        LightKind::Point => "point",
        LightKind::Spot => "spot",
    }
}

fn list_json(light: &LightCandidate, visible: bool) -> Value {
    json!({
        "entity": light.entity.to_bits(),
        "kind": kind_name(light.kind),
        "position": light.position,
        "color": light.color,
        "intensity": light.intensity,
        "radius": light.radius,
        "shadows": light.shadows,
        "visible": visible,
    })
}

fn detail_json(light: &LightCandidate, visible: bool) -> Value {
    let spot = light.kind == LightKind::Spot;
    json!({
        "entity": light.entity.to_bits(),
        "kind": kind_name(light.kind),
        "position": light.position,
        "color": light.color,
        "intensity": light.intensity,
        "radius": light.radius,
        "falloff": light.falloff,
        "height": light.height,
        "shadows": light.shadows,
        "layers": light.layers,
        "visible": visible,
        "direction": if spot { json!(light.direction) } else { Value::Null },
        "inner_angle": if spot { json!(light.inner_angle) } else { Value::Null },
        "outer_angle": if spot { json!(light.outer_angle) } else { Value::Null },
    })
}

fn dropped(world: &World) -> u32 {
    world
        .get_resource::<SpritePass>()
        .map(|pass| pass.stats().lights_dropped)
        .unwrap_or(0)
}

/// `light2d.list`: every point and spot light, up to `limit` (default 500).
pub fn list_lights(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let limit = list_limit(params)?;
    let lights = gather(world);
    let visible = visible_ids(world, &lights);
    let ambient = winning_ambient(world);
    let page: Vec<Value> = lights
        .iter()
        .take(limit)
        .map(|light| list_json(light, visible.contains(&light.entity.to_bits())))
        .collect();
    Ok(json!({
        "total": lights.len(),
        "lights": page,
        "ambient": { "color": ambient.color, "intensity": ambient.intensity },
        "dropped": dropped(world),
    }))
}

/// `light2d.get`: one point or spot light, including the fields `list` omits.
pub fn get_light(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity_param(params)?;
    let lights = gather(world);
    let visible = visible_ids(world, &lights);
    let Some(light) = lights.into_iter().find(|light| light.entity == entity) else {
        return Err(not_light(entity.to_bits()));
    };
    Ok(detail_json(&light, visible.contains(&entity.to_bits())))
}

/// `light2d.occluders`: lists world-space occluder segments and per-chunk tile occlusion data,
/// optionally filtered to one entity (`Occluder2d` or `TileMap`) and/or a world `rect`.
pub fn occluders(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let target = optional_entity_param(params)?;
    let rect = optional_rect_param(params)?;

    let (occluder_rows, map_rows) = if let Some(entity) = target {
        let occ = world.get::<Occluder2d>(entity).cloned();
        let map = world.get::<TileMap>(entity).cloned();
        if occ.is_none() && map.is_none() {
            return Err(RpcError::not_found(
                format!("entity {} has no Occluder2d or TileMap", entity.to_bits()),
                "pass an Occluder2d or TileMap entity id, or omit entity",
            ));
        }
        (
            occ.into_iter().map(|o| (entity, o)).collect(),
            map.into_iter().map(|m| (entity, m)).collect(),
        )
    } else {
        let mut occs: Vec<(Entity, Occluder2d)> = world
            .query::<(Entity, &Occluder2d)>()
            .iter(world)
            .map(|(entity, occ)| (entity, occ.clone()))
            .collect();
        occs.sort_by_key(|(entity, _)| entity.to_bits());
        let mut maps: Vec<(Entity, TileMap)> = world
            .query::<(Entity, &TileMap)>()
            .iter(world)
            .map(|(entity, map)| (entity, map.clone()))
            .collect();
        maps.sort_by_key(|(entity, _)| entity.to_bits());
        (occs, maps)
    };

    let mut all_segments: Vec<Value> = Vec::new();
    for (entity, occ) in &occluder_rows {
        let segs = occluder_segments(
            occ,
            world.get::<GlobalTransform>(*entity),
            world.get::<Transform>(*entity),
        )
        .map_err(|err| bad_polygon(&err))?;
        for seg in segs {
            if rect.is_none_or(|r| segment_intersects_rect(seg.a, seg.b, r)) {
                all_segments.push(segment_json(&seg));
            }
        }
    }

    let mut chunks_json: Vec<Value> = Vec::new();
    for (entity, map_comp) in &map_rows {
        let loaded = world.get_resource::<SpriteAssets>().and_then(|assets| {
            assets
                .tilemap(&map_comp.map)
                .map(|loaded| (Arc::clone(loaded), assets.revision))
        });
        let Some((loaded, revision)) = loaded else {
            continue;
        };
        let cached_chunks: Vec<TileOccluderChunk> =
            if let Some(mut cache) = world.get_resource_mut::<OccluderCache>() {
                cache.sync_map(&map_comp.map, &loaded, revision);
                cache
                    .map_chunks(&map_comp.map)
                    .map(|chunks| chunks.values().cloned().collect())
                    .unwrap_or_default()
            } else {
                let mut temp = OccluderCache::default();
                temp.sync_map(&map_comp.map, &loaded, revision);
                temp.map_chunks(&map_comp.map)
                    .map(|chunks| chunks.values().cloned().collect())
                    .unwrap_or_default()
            };
        let affine = entity_affine(
            world.get::<GlobalTransform>(*entity),
            world.get::<Transform>(*entity),
        );
        let is_identity = affine == regia_core::math::Affine3A::IDENTITY;
        for chunk in cached_chunks {
            if chunk.segments.is_empty() {
                continue;
            }
            let mut segs_out = Vec::new();
            for seg in &chunk.segments {
                let world_seg = if is_identity {
                    *seg
                } else {
                    seg.transformed(&affine)
                };
                if rect.is_none_or(|r| segment_intersects_rect(world_seg.a, world_seg.b, r)) {
                    let val = segment_json(&world_seg);
                    all_segments.push(val.clone());
                    segs_out.push(val);
                }
            }
            if !segs_out.is_empty() {
                chunks_json.push(json!({
                    "map": map_comp.map,
                    "chunk": chunk.chunk,
                    "segments": segs_out,
                }));
            }
        }
    }

    Ok(json!({
        "segments": all_segments,
        "chunks": chunks_json,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_2d::Sprite2dPlugin;
    use regia_core::math::Vec3;

    fn app() -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_scene::ScenePlugin, Sprite2dPlugin));
        app
    }

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref().and_then(|data| data["code"].as_str())
    }

    /// JSON stores an f32 field as f64. Casting back is that field.
    fn f32_json(value: &Value) -> f32 {
        value.as_f64().expect("number") as f32
    }

    #[test]
    fn list_and_get_report_lights_and_the_camera_ambient() {
        let mut app = app();
        let point = app
            .world_mut()
            .spawn((PointLight2d::default(), Transform::from_translation(Vec3::ZERO)))
            .id();
        let spot = app
            .world_mut()
            .spawn((
                SpotLight2d {
                    intensity: 0.4,
                    ..SpotLight2d::default()
                },
                Transform::from_translation(Vec3::new(4.0, 0.0, 0.0)),
            ))
            .id();
        let both = app
            .world_mut()
            .spawn((
                PointLight2d {
                    intensity: 9.0,
                    ..PointLight2d::default()
                },
                SpotLight2d {
                    intensity: 0.2,
                    inner_angle: 0.2,
                    outer_angle: 0.5,
                    ..SpotLight2d::default()
                },
                Transform::from_translation(Vec3::new(8.0, 0.0, 0.0)),
            ))
            .id();
        let camera = app
            .world_mut()
            .spawn(AmbientLight2d {
                color: [0.25, 0.5, 0.0],
                intensity: 0.5,
            })
            .id();
        app.world_mut().resource_mut::<Light2dCamera>().0 = Some(camera);
        {
            let pass = app.world().resource::<SpritePass>();
            let mut state = pass.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.stats.lights_dropped = 4;
        }
        let listed = list_lights(app.world_mut(), &json!({})).expect("list");
        assert_eq!(listed["total"], 3);
        assert_eq!(listed["dropped"], 4);
        assert_eq!(listed["ambient"]["color"], json!([0.25, 0.5, 0.0]));
        assert_eq!(listed["ambient"]["intensity"], 0.5);
        let rows = listed["lights"].as_array().expect("lights");
        let ids: Vec<u64> = rows
            .iter()
            .map(|row| row["entity"].as_u64().expect("entity"))
            .collect();
        let mut by_bits = ids.clone();
        by_bits.sort_unstable();
        assert_eq!(ids, by_bits, "list order is entity bits");
        let point_row = rows
            .iter()
            .find(|row| row["entity"] == point.to_bits())
            .expect("point");
        assert_eq!(point_row["kind"], "point");
        assert_eq!(point_row["visible"], true);
        let both_row = listed["lights"]
            .as_array()
            .expect("lights")
            .iter()
            .find(|row| row["entity"] == both.to_bits())
            .expect("both");
        assert_eq!(both_row["kind"], "spot");
        assert_eq!(f32_json(&both_row["intensity"]), 0.2);
        let page = list_lights(app.world_mut(), &json!({ "limit": 0 })).expect("empty page");
        assert_eq!(page["total"], 3);
        assert_eq!(page["lights"].as_array().expect("page").len(), 0);

        let got = get_light(app.world_mut(), &json!({ "entity": spot.to_bits() })).expect("spot");
        assert_eq!(got["kind"], "spot");
        assert_eq!(f32_json(&got["inner_angle"]), 0.35);
        assert_eq!(f32_json(&got["outer_angle"]), 0.6);
        assert!(got["direction"].is_array());
        let point_got = get_light(app.world_mut(), &json!({ "entity": point.to_bits() })).expect("point");
        assert_eq!(point_got["kind"], "point");
        assert!(point_got["direction"].is_null());
        assert!(point_got["inner_angle"].is_null());
        let both_got = get_light(app.world_mut(), &json!({ "entity": both.to_bits() })).expect("both");
        assert_eq!(both_got["kind"], "spot");
        assert_eq!(f32_json(&both_got["intensity"]), 0.2);
        assert_eq!(f32_json(&both_got["inner_angle"]), 0.2);
    }

    #[test]
    fn bad_params_and_not_a_light() {
        let mut app = app();
        let sprite = app
            .world_mut()
            .spawn((
                regia_2d::Sprite::rect("sheet", [0, 0, 1, 1]),
                Transform::default(),
            ))
            .id();
        let missing = list_lights(app.world_mut(), &json!({ "limit": "many" })).expect_err("limit");
        assert_eq!(code(&missing), Some("light2d_bad_params"));
        let huge = list_lights(app.world_mut(), &json!({ "limit": -1 })).expect_err("negative");
        assert_eq!(code(&huge), Some("light2d_bad_params"));
        let no_entity = get_light(app.world_mut(), &json!({})).expect_err("entity");
        assert_eq!(code(&no_entity), Some("light2d_bad_params"));
        let bad_entity = get_light(app.world_mut(), &json!({ "entity": "x" })).expect_err("type");
        assert_eq!(code(&bad_entity), Some("light2d_bad_params"));
        let not = get_light(app.world_mut(), &json!({ "entity": sprite.to_bits() })).expect_err("sprite");
        assert_eq!(code(&not), Some("light2d_not_light"));
    }
}
