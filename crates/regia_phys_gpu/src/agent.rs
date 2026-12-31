// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol method surface for tier-1 GPU physics:
//! `gpu_physics.status`, `gpu_physics.set_mode`, `gpu_physics.tag_body`,
//! `gpu_physics.untag_body`, `gpu_physics.cast_rays`, `gpu_physics.shape_cast_batch`,
//! `gpu_physics.overlap_batch`, `gpu_physics.take_results`, and `gpu_physics.take_impulses`
//! (`docs/specs/146-gpu-physics.md` § 8; ADR-15690, ADR-15780, ADR-16922).

use regia_phys_core::{BodyId, World};
use serde_json::{Value, json};

use crate::error::GpuPhysicsError;
use crate::guard::RequestedMode;
use crate::queries::{
    DEFAULT_MAX_OVERLAP_HITS, OverlapQuery, OverlapVolume, QueryResults, QueryShape, QueryToken, RayHit,
    RayQuery, ShapeCastQuery,
};
use crate::tier::GpuPhysicsTier;

/// All nine tier-1 GPU physics agent methods (spec 146 § 8).
pub const OWNED_AGENT_METHODS: [&str; 9] = [
    "gpu_physics.status",
    "gpu_physics.set_mode",
    "gpu_physics.tag_body",
    "gpu_physics.untag_body",
    "gpu_physics.cast_rays",
    "gpu_physics.shape_cast_batch",
    "gpu_physics.overlap_batch",
    "gpu_physics.take_results",
    "gpu_physics.take_impulses",
];

/// Dispatch one of [`OWNED_AGENT_METHODS`] against `tier` and `world`.
///
/// # Errors
///
/// Returns the typed [`GpuPhysicsError`] whose [`GpuPhysicsError::code`] matches spec 146 § 8.
pub fn dispatch(
    tier: &mut GpuPhysicsTier,
    world: &World,
    method: &str,
    params: &Value,
) -> Result<Value, GpuPhysicsError> {
    match method {
        "gpu_physics.status" => status(tier, world, params),
        "gpu_physics.set_mode" => set_mode(tier, world, params),
        "gpu_physics.tag_body" => tag_body(tier, world, params),
        "gpu_physics.untag_body" => untag_body(tier, world, params),
        "gpu_physics.cast_rays" => cast_rays(tier, world, params),
        "gpu_physics.shape_cast_batch" => shape_cast_batch(tier, world, params),
        "gpu_physics.overlap_batch" => overlap_batch(tier, world, params),
        "gpu_physics.take_results" => take_results(tier, world, params),
        "gpu_physics.take_impulses" => take_impulses(tier, world, params),
        _ => Err(GpuPhysicsError::BadParams),
    }
}

/// `gpu_physics.status`: returns `{ mode, reason, body_cap, solver, platform, pipeline, ... }`.
///
/// On a lockstep world, returns `{ "mode": "off", "reason": "lockstep_refused", "body_cap": 0,
/// "solver": "xpbd_colored_gs", ... }` without error.
///
/// # Errors
///
/// Returns [`GpuPhysicsError::BadParams`] if `params` is neither an object nor `null`.
pub fn status(tier: &GpuPhysicsTier, world: &World, params: &Value) -> Result<Value, GpuPhysicsError> {
    if !matches!(params, Value::Null | Value::Object(_)) {
        return Err(GpuPhysicsError::BadParams);
    }
    Ok(status_json(tier, world))
}

/// Builds the enriched JSON status payload for `tier` and `world`.
#[must_use]
pub fn status_json(tier: &GpuPhysicsTier, world: &World) -> Value {
    let base = tier.status(world);
    let stats = tier.frame_stats();
    json!({
        "mode": base.mode.as_str(),
        "reason": base.reason,
        "body_cap": base.body_cap,
        "solver": base.solver,
        "platform": tier.platform().as_str(),
        "pipeline": tier.pipeline_variant().as_str(),
        "occupied_slots": tier.occupied_slot_count(),
        "cpu_obstacles": tier.cpu_obstacle_count(),
        "staging_copies": stats.pose_readback_copies,
        "buffer_creations": tier.buffer_creations(),
        "gpu_dispatches": stats.gpu_integrate_dispatches,
        "gpu_queries": tier.gpu_query_count(),
        "cpu_steps": stats.cpu_steps,
        "double_stepped": stats.double_stepped_bodies,
    })
}

/// `gpu_physics.set_mode`: switches between `auto`, `gpu`, and `cpu`.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, or `ComputeUnavailable`.
pub fn set_mode(tier: &mut GpuPhysicsTier, world: &World, params: &Value) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let Some(obj) = params.as_object() else {
        return Err(GpuPhysicsError::BadParams);
    };
    let Some(mode_str) = obj.get("mode").and_then(Value::as_str) else {
        return Err(GpuPhysicsError::BadParams);
    };
    let requested = RequestedMode::parse(mode_str)?;
    let _ = tier.set_mode(world, requested)?;
    Ok(status_json(tier, world))
}

/// `gpu_physics.tag_body`: tags `{ body, generation }` into the dense GPU SoA layout.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, `ShapeUnsupported`, `BodyCap`, or `UnknownBody`.
pub fn tag_body(tier: &mut GpuPhysicsTier, world: &World, params: &Value) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let (id, generation) = parse_body_and_generation(params)?;
    let slot = tier.tag_body(world, id, generation)?;
    Ok(json!({ "slot": slot }))
}

/// `gpu_physics.untag_body`: removes `{ body, generation }` from the dense GPU SoA layout.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, or `UnknownBody`.
pub fn untag_body(
    tier: &mut GpuPhysicsTier,
    world: &World,
    params: &Value,
) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let (id, generation) = parse_body_and_generation(params)?;
    tier.untag_body(world, id, generation)?;
    Ok(json!({ "ok": true }))
}

/// `gpu_physics.cast_rays`: submits a batch of rays and returns `{ "token": "<id>" }`.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
pub fn cast_rays(tier: &mut GpuPhysicsTier, world: &World, params: &Value) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let rays = parse_ray_batch(params)?;
    let token = tier.cast_rays(world, &rays)?;
    Ok(json!({ "token": token.as_str() }))
}

/// `gpu_physics.shape_cast_batch`: submits a batch of shape casts and returns `{ "token": "<id>" }`.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
pub fn shape_cast_batch(
    tier: &mut GpuPhysicsTier,
    world: &World,
    params: &Value,
) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let casts = parse_shape_cast_batch(params)?;
    let token = tier.shape_cast_batch(world, &casts)?;
    Ok(json!({ "token": token.as_str() }))
}

/// `gpu_physics.overlap_batch`: submits a batch of AABB/sphere overlaps and returns `{ "token": "<id>" }`.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, `BodyCap`, or `ComputeUnavailable`.
pub fn overlap_batch(
    tier: &mut GpuPhysicsTier,
    world: &World,
    params: &Value,
) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let queries = parse_overlap_batch(params)?;
    let token = tier.overlap_batch(world, &queries)?;
    Ok(json!({ "token": token.as_str() }))
}

/// `gpu_physics.take_results`: consumes `{ "token": "<id>" }` on frame N+1 and returns
/// `{ "ready": true, "kind": ..., "hits": [ ... ] }`.
///
/// # Errors
///
/// Returns `LockstepRefused`, `ResultsNotReady`, `UnknownToken`, `BadParams`, or `ComputeUnavailable`.
pub fn take_results(
    tier: &mut GpuPhysicsTier,
    world: &World,
    params: &Value,
) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    let Some(token_str) = params
        .as_object()
        .and_then(|o| o.get("token"))
        .and_then(Value::as_str)
    else {
        return Err(GpuPhysicsError::BadParams);
    };
    if token_str.is_empty() {
        return Err(GpuPhysicsError::BadParams);
    }
    let results = tier.take_results(world, &QueryToken::from(token_str))?;
    Ok(query_results_to_json(&results))
}

/// `gpu_physics.take_impulses`: drains the oldest one-frame-late kinematic impulse batch and
/// returns `{ "frame": <u64>, "impulses": [ { "body", "generation", "impulse": [3], "point": [3] } ] }`.
///
/// # Errors
///
/// Returns `LockstepRefused`, `BadParams`, or `ComputeUnavailable`.
pub fn take_impulses(
    tier: &mut GpuPhysicsTier,
    world: &World,
    params: &Value,
) -> Result<Value, GpuPhysicsError> {
    if tier.status(world).reason == crate::guard::REASON_LOCKSTEP_REFUSED {
        return Err(GpuPhysicsError::LockstepRefused);
    }
    if !matches!(params, Value::Null | Value::Object(_)) {
        return Err(GpuPhysicsError::BadParams);
    }
    let batch = tier.take_impulses(world)?;
    let impulses: Vec<Value> = batch
        .impulses
        .iter()
        .map(|rec| {
            json!({
                "body": rec.cpu_body.index() as u32,
                "generation": rec.generation,
                "impulse": rec.impulse,
                "point": rec.point,
            })
        })
        .collect();
    Ok(json!({
        "frame": batch.frame,
        "impulses": impulses,
    }))
}

/// Formats a [`GpuPhysicsError`] as an agent JSON error payload `{ code, message }`.
#[must_use]
pub fn error_payload(err: GpuPhysicsError) -> Value {
    json!({
        "code": err.code(),
        "message": err.to_string(),
    })
}

/// Formats [`QueryResults`] into the spec 146 § 8 JSON payload `{ ready, kind, hits }`.
#[must_use]
pub fn query_results_to_json(results: &QueryResults) -> Value {
    let hits: Vec<Value> = match results {
        QueryResults::Rays(list) | QueryResults::ShapeCasts(list) => {
            list.iter().map(|opt| ray_hit_to_json(*opt)).collect()
        }
        QueryResults::Overlaps(list) => list
            .iter()
            .map(|ov| {
                json!({
                    "slots": ov.slots,
                    "truncated": ov.truncated,
                })
            })
            .collect(),
    };
    json!({
        "ready": true,
        "kind": results.kind().as_str(),
        "hits": hits,
    })
}

fn ray_hit_to_json(hit: Option<RayHit>) -> Value {
    match hit {
        None => json!({ "hit": false }),
        Some(h) => json!({
            "hit": true,
            "source": h.source.as_str(),
            "slot": h.slot,
            "body": h.body.map(|k| k.id.index() as u32),
            "generation": h.body.map(|k| k.generation),
            "static_id": h.static_id,
            "fraction": h.fraction,
            "normal": h.normal,
        }),
    }
}

fn parse_body_and_generation(params: &Value) -> Result<(BodyId, u32), GpuPhysicsError> {
    let Some(obj) = params.as_object() else {
        return Err(GpuPhysicsError::BadParams);
    };
    let Some(body_u64) = obj.get("body").and_then(Value::as_u64) else {
        return Err(GpuPhysicsError::BadParams);
    };
    let Some(gen_u64) = obj.get("generation").and_then(Value::as_u64) else {
        return Err(GpuPhysicsError::BadParams);
    };
    let body_idx = u32::try_from(body_u64).map_err(|_| GpuPhysicsError::BadParams)?;
    let generation = u32::try_from(gen_u64).map_err(|_| GpuPhysicsError::BadParams)?;
    if i32::try_from(body_idx).is_err() {
        return Err(GpuPhysicsError::BadParams);
    }
    Ok((BodyId::from_index(body_idx), generation))
}

fn parse_vec3(val: &Value) -> Result<[f32; 3], GpuPhysicsError> {
    let Some(arr) = val.as_array() else {
        return Err(GpuPhysicsError::BadParams);
    };
    if arr.len() != 3 {
        return Err(GpuPhysicsError::BadParams);
    }
    let mut out = [0.0_f32; 3];
    for (dst, item) in out.iter_mut().zip(arr.iter()) {
        let Some(v) = item.as_f64() else {
            return Err(GpuPhysicsError::BadParams);
        };
        let f = v as f32;
        if !f.is_finite() {
            return Err(GpuPhysicsError::BadParams);
        }
        *dst = f;
    }
    Ok(out)
}

fn parse_quat(val: &Value) -> Result<[f32; 4], GpuPhysicsError> {
    let Some(arr) = val.as_array() else {
        return Err(GpuPhysicsError::BadParams);
    };
    if arr.len() != 4 {
        return Err(GpuPhysicsError::BadParams);
    }
    let mut out = [0.0_f32; 4];
    for (dst, item) in out.iter_mut().zip(arr.iter()) {
        let Some(v) = item.as_f64() else {
            return Err(GpuPhysicsError::BadParams);
        };
        let f = v as f32;
        if !f.is_finite() {
            return Err(GpuPhysicsError::BadParams);
        }
        *dst = f;
    }
    Ok(out)
}

fn parse_f32(val: &Value) -> Result<f32, GpuPhysicsError> {
    let Some(v) = val.as_f64() else {
        return Err(GpuPhysicsError::BadParams);
    };
    let f = v as f32;
    if !f.is_finite() {
        return Err(GpuPhysicsError::BadParams);
    }
    Ok(f)
}

fn parse_optional_u32(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    default: u32,
) -> Result<u32, GpuPhysicsError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(GpuPhysicsError::BadParams),
    }
}

/// The object at `key`: `None` when the key is absent or null. Any other JSON type is refused, so a
/// wrong-typed value never reads as an absent one.
fn parse_optional_object<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a serde_json::Map<String, Value>>, GpuPhysicsError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(GpuPhysicsError::BadParams),
    }
}

fn parse_ray_batch(params: &Value) -> Result<Vec<RayQuery>, GpuPhysicsError> {
    let Some(arr) = params
        .as_object()
        .and_then(|o| o.get("rays"))
        .and_then(Value::as_array)
    else {
        return Err(GpuPhysicsError::BadParams);
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(GpuPhysicsError::BadParams);
        };
        let origin = parse_vec3(obj.get("origin").ok_or(GpuPhysicsError::BadParams)?)?;
        let direction = parse_vec3(obj.get("direction").ok_or(GpuPhysicsError::BadParams)?)?;
        let max_distance = parse_f32(obj.get("max_distance").ok_or(GpuPhysicsError::BadParams)?)?;
        let mask = parse_optional_u32(obj, "mask", u32::MAX)?;
        let ray = RayQuery {
            origin,
            direction,
            max_distance,
            mask,
        };
        let _ = ray.to_gpu_record()?;
        out.push(ray);
    }
    Ok(out)
}

fn parse_shape_cast_batch(params: &Value) -> Result<Vec<ShapeCastQuery>, GpuPhysicsError> {
    let Some(arr) = params
        .as_object()
        .and_then(|o| o.get("casts"))
        .and_then(Value::as_array)
    else {
        return Err(GpuPhysicsError::BadParams);
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(GpuPhysicsError::BadParams);
        };
        let shape_obj = obj
            .get("shape")
            .and_then(Value::as_object)
            .ok_or(GpuPhysicsError::BadParams)?;
        let kind = shape_obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or(GpuPhysicsError::BadParams)?;
        let shape = match kind {
            "sphere" => QueryShape::Sphere {
                radius: parse_f32(shape_obj.get("radius").ok_or(GpuPhysicsError::BadParams)?)?,
            },
            "capsule" => QueryShape::Capsule {
                radius: parse_f32(shape_obj.get("radius").ok_or(GpuPhysicsError::BadParams)?)?,
                half_height: parse_f32(shape_obj.get("half_height").ok_or(GpuPhysicsError::BadParams)?)?,
            },
            "box" => QueryShape::Box {
                half_extents: parse_vec3(shape_obj.get("half_extents").ok_or(GpuPhysicsError::BadParams)?)?,
            },
            _ => return Err(GpuPhysicsError::BadParams),
        };
        let xf_obj = obj
            .get("transform")
            .and_then(Value::as_object)
            .ok_or(GpuPhysicsError::BadParams)?;
        let position = parse_vec3(xf_obj.get("position").ok_or(GpuPhysicsError::BadParams)?)?;
        let orientation = match xf_obj.get("orientation") {
            None | Some(Value::Null) => [0.0, 0.0, 0.0, 1.0],
            Some(v) => parse_quat(v)?,
        };
        let displacement = parse_vec3(obj.get("displacement").ok_or(GpuPhysicsError::BadParams)?)?;
        let mask = parse_optional_u32(obj, "mask", u32::MAX)?;
        let cast = ShapeCastQuery {
            shape,
            position,
            orientation,
            displacement,
            mask,
        };
        let _ = cast.to_gpu_record()?;
        out.push(cast);
    }
    Ok(out)
}

fn parse_overlap_batch(params: &Value) -> Result<Vec<OverlapQuery>, GpuPhysicsError> {
    let Some(arr) = params
        .as_object()
        .and_then(|o| o.get("queries"))
        .and_then(Value::as_array)
    else {
        return Err(GpuPhysicsError::BadParams);
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(GpuPhysicsError::BadParams);
        };
        let max_hits = parse_optional_u32(obj, "max_hits", DEFAULT_MAX_OVERLAP_HITS)?;
        let mask = parse_optional_u32(obj, "mask", u32::MAX)?;
        let volume = if let Some(aabb_obj) = parse_optional_object(obj, "aabb")? {
            OverlapVolume::Aabb {
                min: parse_vec3(aabb_obj.get("min").ok_or(GpuPhysicsError::BadParams)?)?,
                max: parse_vec3(aabb_obj.get("max").ok_or(GpuPhysicsError::BadParams)?)?,
            }
        } else if let Some(sph_obj) = parse_optional_object(obj, "sphere")? {
            OverlapVolume::Sphere {
                center: parse_vec3(sph_obj.get("center").ok_or(GpuPhysicsError::BadParams)?)?,
                radius: parse_f32(sph_obj.get("radius").ok_or(GpuPhysicsError::BadParams)?)?,
            }
        } else {
            match obj.get("kind").and_then(Value::as_str) {
                Some("aabb") => OverlapVolume::Aabb {
                    min: parse_vec3(obj.get("min").ok_or(GpuPhysicsError::BadParams)?)?,
                    max: parse_vec3(obj.get("max").ok_or(GpuPhysicsError::BadParams)?)?,
                },
                Some("sphere") => OverlapVolume::Sphere {
                    center: parse_vec3(obj.get("center").ok_or(GpuPhysicsError::BadParams)?)?,
                    radius: parse_f32(obj.get("radius").ok_or(GpuPhysicsError::BadParams)?)?,
                },
                _ => return Err(GpuPhysicsError::BadParams),
            }
        };
        let q = OverlapQuery {
            volume,
            max_hits,
            mask,
        };
        let _ = q.to_gpu_record(0)?;
        out.push(q);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use regia_phys_core::{Mode, WorldDef};

    use super::*;
    use crate::guard::{PickerConfig, WorldAuthority};

    #[test]
    fn bad_params_and_unknown_method_return_bad_params() {
        let world = World::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        let mut tier =
            GpuPhysicsTier::with_no_compute(WorldAuthority::for_core_world(&world), PickerConfig::default());
        assert_eq!(
            dispatch(&mut tier, &world, "gpu_physics.unknown", &json!({})).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert_eq!(
            status(&tier, &world, &json!(42)).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert_eq!(
            set_mode(&mut tier, &world, &json!({ "mode": "bogus" })).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert_eq!(
            tag_body(&mut tier, &world, &json!({ "body": -1, "generation": 0 })).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert_eq!(
            cast_rays(&mut tier, &world, &json!({ "rays": "nope" })).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert_eq!(
            take_results(&mut tier, &world, &json!({ "token": "" })).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert_eq!(
            take_results(&mut tier, &world, &json!({ "token": "missing" })).err(),
            Some(GpuPhysicsError::UnknownToken)
        );
        assert_eq!(
            take_impulses(&mut tier, &world, &json!(123)).err(),
            Some(GpuPhysicsError::BadParams)
        );
        let payload = error_payload(GpuPhysicsError::LockstepRefused);
        assert_eq!(payload["code"], json!("lockstep_refused"));
    }

    #[test]
    fn a_wrong_typed_overlap_volume_is_refused_not_skipped() {
        let world = World::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        let mut tier =
            GpuPhysicsTier::with_no_compute(WorldAuthority::for_core_world(&world), PickerConfig::default());
        let sphere = json!({ "center": [0.0, 0.0, 0.0], "radius": 1.0 });
        let (min, max) = (json!([0.0, 0.0, 0.0]), json!([1.0, 1.0, 1.0]));

        // A present `aabb` that is not an object must not fall through to the valid `sphere` beside it.
        for aabb in [json!(5), json!("box"), json!([0.0, 1.0]), json!(true)] {
            let params = json!({ "queries": [{ "aabb": aabb, "sphere": sphere }] });
            assert_eq!(
                overlap_batch(&mut tier, &world, &params).err(),
                Some(GpuPhysicsError::BadParams),
                "aabb {aabb}"
            );
        }

        // A present `sphere` that is not an object must not fall through to the flat `kind` form.
        for wrong in [json!(5), json!("ball"), json!([0.0, 1.0]), json!(false)] {
            let params = json!({ "queries": [{ "sphere": wrong, "kind": "aabb", "min": min, "max": max }] });
            assert_eq!(
                overlap_batch(&mut tier, &world, &params).err(),
                Some(GpuPhysicsError::BadParams),
                "sphere {wrong}"
            );
        }

        // A null volume reads as an absent one: the entry is answered through its other form.
        for params in [
            json!({ "queries": [{ "aabb": null, "sphere": sphere }] }),
            json!({ "queries": [{ "sphere": null, "kind": "aabb", "min": min, "max": max }] }),
        ] {
            let reply = overlap_batch(&mut tier, &world, &params);
            assert!(
                matches!(&reply, Ok(v) if v["token"].is_string()),
                "{params}: {reply:?}"
            );
        }
    }
}
