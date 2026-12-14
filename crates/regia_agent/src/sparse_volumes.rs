// SPDX-License-Identifier: MPL-2.0
//! Sparse density volume methods (ADR-11222, `book/agents/sparse-volumes.md`).
use crate::protocol::{self, RpcError};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_fluid::{FluidWorld, PointKind};
use regia_render::sparse_volumes::{SparseVolume, SparseVolumeInstance, VolumeQuality};
use serde_json::{Value, json};
use std::sync::Arc;

fn error(reason: &str, message: impl Into<String>) -> RpcError {
    let mut e = RpcError::new(
        protocol::INVALID_PARAMS,
        "F0002",
        message,
        "see book/agents/sparse-volumes.md",
    );
    if let Some(Value::Object(data)) = &mut e.data {
        data.insert("reason".into(), json!(reason));
    }
    e
}
fn integer(params: &Value, key: &str) -> Result<u64, RpcError> {
    params
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| error("volume_bad_param", format!("{key} must be an unsigned integer")))
}

/// `render.volumes`: resident CPU field counts and payload bytes, plus quality.
/// `march_ms` is null until a GPU timestamp for this pass is available.
pub fn get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let march_ms = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .and_then(|renderer| renderer.0.sparse_volume_march_ms());
    let quality = world.get_resource::<VolumeQuality>().copied().unwrap_or_default();
    let mut query = world.query::<&SparseVolumeInstance>();
    let mut count = 0usize;
    let mut bricks = 0usize;
    let mut bytes = 0usize;
    for instance in query.iter(world) {
        count += 1;
        bricks += instance.field.brick_count();
        bytes += instance.field.bytes();
    }
    Ok(
        json!({"count":count,"bricks":bricks,"bytes":bytes,"march_ms":march_ms,"steps":quality.steps,"shadow_res":quality.shadow_res}),
    )
}

/// `render.set_volume_quality`: validate the entire request before changing the world.
pub fn set_quality(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut quality = world.get_resource::<VolumeQuality>().copied().unwrap_or_default();
    if params.get("steps").is_some() {
        let value = integer(params, "steps")?;
        if !(1..=8192).contains(&value) {
            return Err(error("volume_bad_param", "steps must be 1..8192"));
        }
        quality.steps = value as u32;
    }
    if params.get("shadow_res").is_some() {
        let value = integer(params, "shadow_res")?;
        if !(1..=64).contains(&value) {
            return Err(error("volume_bad_param", "shadow_res must be 1..64"));
        }
        quality.shadow_res = value as u32;
    }
    world.insert_resource(quality);
    get(world, &Value::Null)
}

/// `scene.volume_from_fluid { fluid_entity, frame }`: deposits one baked liquid frame into
/// an immutable volume entity, preserving one eighth of a cell of density per liquid particle.
#[tracing::instrument(skip_all)]
pub fn from_fluid(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = u32::try_from(integer(params, "fluid_entity")?)
        .map_err(|_| error("volume_bad_param", "fluid_entity exceeds u32"))?;
    let frame_index = usize::try_from(integer(params, "frame")?)
        .map_err(|_| error("volume_bad_param", "frame exceeds usize"))?;
    let mut query = world.query::<&SparseVolumeInstance>();
    if query.iter(world).count() >= 16 {
        return Err(error("volume_limit", "at most 16 volume entities"));
    }
    let fluids = world
        .get_resource::<FluidWorld>()
        .ok_or_else(|| error("volume_fluid_not_found", "no fluid simulations"))?;
    let entry = fluids
        .get(id)
        .ok_or_else(|| error("volume_fluid_not_found", "no simulation with that id"))?;
    let cache = entry
        .cache
        .as_ref()
        .ok_or_else(|| error("volume_no_bake", "fluid.bake must run first"))?;
    let frame = cache
        .play(frame_index)
        .map_err(|e| error(e.code(), e.to_string()))?;
    let dims = entry.sim.dims();
    let points: Vec<Vec3> = frame
        .positions
        .iter()
        .zip(&frame.kinds)
        .filter(|(_, kind)| **kind == PointKind::Liquid as u8)
        .map(|(point, _)| Vec3::from_array(*point))
        .collect();
    let liquid_particles = points.len();
    let field = SparseVolume::from_points(
        [dims.nx as u32, dims.ny as u32, dims.nz as u32],
        dims.origin,
        dims.dx,
        points,
        0.125,
    )
    .map_err(|e| error(e.0, e.to_string()))?;
    let total_density = field.total_density();
    let bricks = field.brick_count();
    let bytes = field.bytes();
    let entity = world
        .spawn(SparseVolumeInstance {
            field: Arc::new(field),
            albedo: [0.9; 3],
            asymmetry: 0.2,
        })
        .id();
    Ok(
        json!({"entity":entity.to_bits(),"fluid_entity":id,"frame":frame_index,"liquid_particles":liquid_particles,"total_density":total_density,"bricks":bricks,"bytes":bytes}),
    )
}
