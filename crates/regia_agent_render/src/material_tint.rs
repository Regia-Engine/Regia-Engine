// SPDX-License-Identifier: MPL-2.0
//! Read-only factor preview of a checked material copy.

use regia_app::prelude::*;
use regia_render::{LabMaterial, MeshRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn color<const N: usize>(params: &Value, name: &str) -> Result<[f32; N], RpcError> {
    let values = crate::params::opt_array(params, name)?
        .filter(|values| values.len() == N)
        .ok_or_else(|| RpcError::invalid_params(format!("`{name}` needs exactly {N} finite numbers")))?;
    let mut result = [0.0; N];
    for (channel, value) in result.iter_mut().zip(values) {
        *channel = value
            .as_f64()
            .ok_or_else(|| RpcError::invalid_params(format!("`{name}` needs finite numbers")))?
            as f32;
    }
    Ok(result)
}

fn factors(material: &LabMaterial) -> Value {
    json!({
        "base_color": material.base_color,
        "emissive": material.emissive,
        "emissive_intensity": material.emissive_intensity,
        "alpha_mode": material.alpha_mode,
        "alpha_cutoff": material.alpha_cutoff,
        "surface_graph": material.surface_graph.is_some(),
    })
}

/// Returns source and tinted factors without replacing or editing the entity's material.
#[doc(hidden)]
pub fn preview(world: &World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::scene::entity_from(params)?;
    let base_color = color(params, "base_color")?;
    let emissive = color(params, "emissive")?;
    let intensity = crate::params::opt_f64(params, "emissive_intensity")?
        .ok_or_else(|| RpcError::invalid_params("`emissive_intensity` is required"))?
        as f32;
    let renderer = world.get::<MeshRenderer>(entity).ok_or_else(|| {
        RpcError::not_found(
            "entity has no MeshRenderer",
            "pick a mesh entity from scene.query_entities",
        )
    })?;
    let tinted = renderer
        .material
        .tinted(base_color, emissive, intensity)
        .ok_or_else(|| {
            RpcError::invalid_params("tint factors and emissive products must be finite f32 values")
        })?;
    Ok(json!({
        "entity": entity.to_bits(),
        "source": factors(&renderer.material),
        "tinted": factors(&tinted),
        "applied": false,
    }))
}
