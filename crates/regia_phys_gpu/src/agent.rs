// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol method surface for tier-1 GPU physics core:
//! `gpu_physics.status`, `gpu_physics.set_mode`, `gpu_physics.tag_body`, and
//! `gpu_physics.untag_body` (spec 146 § 8, ADR-15690).

use regia_phys_core::{BodyId, World};
use serde_json::{Value, json};

use crate::error::GpuPhysicsError;
use crate::guard::RequestedMode;
use crate::tier::GpuPhysicsTier;

/// Agent methods provided by the tier-1 core surface.
pub const OWNED_AGENT_METHODS: [&str; 4] = [
    "gpu_physics.status",
    "gpu_physics.set_mode",
    "gpu_physics.tag_body",
    "gpu_physics.untag_body",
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
        "staging_copies": stats.pose_readback_copies,
        "buffer_creations": tier.buffer_creations(),
        "gpu_dispatches": stats.gpu_integrate_dispatches,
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

/// Formats a [`GpuPhysicsError`] as an agent JSON error payload `{ code, message }`.
#[must_use]
pub fn error_payload(err: GpuPhysicsError) -> Value {
    json!({
        "code": err.code(),
        "message": err.to_string(),
    })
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
        let payload = error_payload(GpuPhysicsError::LockstepRefused);
        assert_eq!(payload["code"], json!("lockstep_refused"));
    }
}
