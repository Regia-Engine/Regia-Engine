// SPDX-License-Identifier: MPL-2.0
//! Inspection and isolated preview of the Fast visual scene (ADR-15598).

use regia_app::prelude::World;
use regia_phys_core::debris::{ChunkKindSpec, SpawnChunkRequest};
use regia_phys_core::linalg::Transform;
use regia_phys_core::ragdoll::RagdollSettings;
use regia_phys_core::{Material, Quaternion, Shape, Vec3};
use regia_physics::presentation::{PresentationBudget, PresentationWorld};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn stats(fx: &PresentationWorld) -> Value {
    let s = fx.stats();
    json!({ "steps": s.steps, "chunks": s.chunks, "ragdolls": s.ragdolls, "parts": s.parts,
        "joints": s.joints, "body_slots": s.body_slots, "budget_drops": s.budget_drops })
}

#[doc(hidden)]
pub fn state(world: &World, params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("physics.presentation_state", params, &[])?;
    let Some(fx) = world.get_resource::<PresentationWorld>() else {
        return Ok(json!({ "present": false, "stats": null, "budget": null }));
    };
    let b = fx.budget();
    Ok(json!({ "present": true, "stats": stats(fx), "budget": {
        "max_bodies": b.max_bodies, "max_joints": b.max_joints, "max_spawn_attempts": b.max_spawn_attempts
    } }))
}

fn invalid(message: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "presentation_preview_invalid",
        message.to_string(),
        "use a position and impulse within +/-10000 per axis and 0 to 120 steps",
    )
}

fn vector(params: &Value, field: &str, fallback: Vec3) -> Result<Vec3, RpcError> {
    let Some(input) = params.get(field).filter(|v| !v.is_null()) else {
        return Ok(fallback);
    };
    let v: [f32; 3] =
        <[f32; 3]>::deserialize(input).map_err(|_| invalid(format!("{field} requires three numbers")))?;
    if !v.iter().all(|x| x.is_finite() && x.abs() <= 10_000.0) {
        return Err(invalid(format!("{field} exceeds the preview bounds")));
    }
    Ok(Vec3::new(v[0], v[1], v[2]))
}

#[doc(hidden)]
pub fn preview(params: &Value) -> Result<Value, RpcError> {
    crate::params::check_known_and_types("physics.presentation_preview", params, &[])
        .map_err(|err| invalid(err.message))?;
    let origin = vector(params, "position", Vec3::new(0.0, 3.0, 0.0))?;
    let impulse = vector(params, "impulse", Vec3::X)?;
    let steps = crate::params::opt_u64(params, "steps")
        .map_err(|err| invalid(err.message))?
        .unwrap_or(1);
    if steps > 120 {
        return Err(invalid("steps exceeds 120"));
    }
    let mut fx = PresentationWorld::new(PresentationBudget::default(), 0.0).map_err(invalid)?;
    let piece = fx
        .spawn_debris(SpawnChunkRequest {
            position: origin,
            rotation: Quaternion::IDENTITY,
            orientation_rad: [0.0; 3],
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            lifetime: Some(3.0),
            kind: ChunkKindSpec::rigid(Shape::sphere(Vec3::ZERO, 0.2), 10.0, Material::default()),
        })
        .map_err(invalid)?;
    let settings = RagdollSettings::humanoid(Vec3::ZERO, RagdollSettings::RAGDOLL_PROFILE);
    let poses: Vec<_> = settings
        .parts
        .iter()
        .map(|p| Transform::new(origin + Vec3::Z.scale(2.0) + p.body.position, p.body.rotation))
        .collect();
    let doll = fx.spawn_ragdoll(&settings, &poses, 3.0).map_err(invalid)?;
    fx.impulse_debris(piece, impulse);
    fx.impulse_ragdoll(doll, 0, impulse);
    for _ in 0..steps {
        fx.step();
    }
    Ok(json!({
        "chunk_position": fx.debris_pose(piece).map(|p| p.position.to_array()),
        "part_positions": (0..poses.len()).map(|i| fx.ragdoll_pose(doll, i).map(|p| p.p.to_array())).collect::<Vec<_>>(),
        "stats": stats(&fx)
    }))
}
