// SPDX-License-Identifier: MPL-2.0
//! Agent methods for material physical tile size and 16-bit height-map inspection
//! (`book/agents/material-real-size.md`, ADR-15974):
//! `material.real_size` reads a mesh entity's `real_size_mm`, derived `world_uv_scale`, and
//! height-map precision; `material.set_real_size` edits `real_size_mm` copy-on-write on the
//! entity's material.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_render::{CpuMaterial, MeshRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;
use crate::scene::entity_from;

fn mesh_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = entity_from(params)?;
    if world.get::<MeshRenderer>(entity).is_none() {
        return Err(RpcError::not_found(
            format!("entity {} has no MeshRenderer", entity.to_bits()),
            "material physical size belongs to a mesh entity: pick one from scene.query_entities",
        ));
    }
    Ok(entity)
}

fn height_map_json(material: &CpuMaterial) -> Value {
    if let Some(h16) = &material.height_map_16 {
        json!({
            "present": true,
            "bit_depth": 16,
            "width": h16.width,
            "height": h16.height,
        })
    } else if let Some(h8) = &material.height_map {
        json!({
            "present": true,
            "bit_depth": 8,
            "width": h8.width,
            "height": h8.height,
        })
    } else {
        json!({
            "present": false,
            "bit_depth": Value::Null,
            "width": Value::Null,
            "height": Value::Null,
        })
    }
}

fn state_json(material: &CpuMaterial) -> Value {
    let real_size = material
        .real_size_mm
        .map(|[w, h]| json!([w, h]))
        .unwrap_or(Value::Null);
    let world_uv_scale = material
        .world_uv_scale()
        .map(|[u, v]| json!([u, v]))
        .unwrap_or(Value::Null);
    json!({
        "real_size_mm": real_size,
        "world_uv_scale": world_uv_scale,
        "height_map": height_map_json(material),
    })
}

fn parse_real_size_mm(params: &Value) -> Result<Option<[f32; 2]>, RpcError> {
    let obj = params
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
    let Some(val) = obj.get("real_size_mm") else {
        return Err(RpcError::invalid_params(
            "`real_size_mm` is required (a [width_mm, height_mm] array or null)",
        ));
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array().filter(|a| a.len() == 2) else {
        return Err(RpcError::invalid_params(
            "`real_size_mm` must be null or a 2-element array [width_mm, height_mm]",
        ));
    };
    let mut out = [0.0f32; 2];
    for (i, item) in arr.iter().enumerate() {
        let Some(v) = item.as_f64().filter(|v| v.is_finite()) else {
            return Err(RpcError::invalid_params(
                "`real_size_mm` entries must be finite positive numbers",
            ));
        };
        let f = v as f32;
        if !(f.is_finite() && f > 0.0) {
            return Err(RpcError::invalid_params(
                "`real_size_mm` entries must be finite positive f32 numbers",
            ));
        }
        out[i] = f;
    }
    if regia_asset::real_size_mm_to_uv_scale(out).is_none() {
        return Err(RpcError::invalid_params(
            "`real_size_mm` values are too small to produce a finite world UV scale",
        ));
    }
    Ok(Some(out))
}

/// `material.real_size { entity }`: returns `{ entity, real_size_mm, world_uv_scale, height_map }`.
pub fn get(world: &World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let Some(renderer) = world.get::<MeshRenderer>(entity) else {
        return Err(RpcError::not_found("mesh renderer vanished", "retry"));
    };
    let mut out = state_json(&renderer.material);
    if let Value::Object(map) = &mut out {
        map.insert("entity".into(), json!(entity.to_bits()));
    }
    Ok(out)
}

/// `material.set_real_size { entity, real_size_mm }`: sets or clears `real_size_mm` on the
/// entity's material (copy-on-write) and returns `{ entity, before, after }`.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let next = parse_real_size_mm(params)?;
    let Some(mut renderer) = world.get_mut::<MeshRenderer>(entity) else {
        return Err(RpcError::not_found("mesh renderer vanished", "retry"));
    };
    let before = state_json(&renderer.material);
    if renderer.material.real_size_mm != next {
        let mut material = (*renderer.material).clone();
        material.real_size_mm = next;
        renderer.material = Arc::new(material);
    }
    let after = state_json(&renderer.material);
    Ok(json!({ "entity": entity.to_bits(), "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{CpuMesh, LabHeight16, LabTexture, LabVertex};

    fn world_with_mesh(material: CpuMaterial) -> (World, Entity, Arc<CpuMaterial>) {
        let mut world = World::new();
        let shared = Arc::new(material);
        let vertices = vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3];
        let entity = world
            .spawn(MeshRenderer::new(
                Arc::new(CpuMesh {
                    vertices,
                    indices: vec![0, 1, 2],
                }),
                shared.clone(),
            ))
            .id();
        (world, entity, shared)
    }

    #[test]
    fn set_edits_copy_computes_world_uv_scale_and_clears() {
        let (mut world, e, shared) = world_with_mesh(CpuMaterial::default());
        let id = e.to_bits();
        let initial = get(&world, &json!({ "entity": id })).expect("get");
        assert_eq!(initial["real_size_mm"], Value::Null);
        assert_eq!(initial["world_uv_scale"], Value::Null);
        assert_eq!(initial["height_map"]["present"], false);

        let updated = set(
            &mut world,
            &json!({ "entity": id, "real_size_mm": [500.0, 500.0] }),
        )
        .expect("set");
        assert_eq!(updated["before"]["real_size_mm"], Value::Null);
        assert_eq!(updated["after"]["real_size_mm"], json!([500.0, 500.0]));
        assert_eq!(updated["after"]["world_uv_scale"], json!([2.0, 2.0]));
        assert_eq!(shared.real_size_mm, None, "shared material stays untouched");

        let held = world.get::<MeshRenderer>(e).expect("renderer").material.clone();
        // Same value keeps the Arc.
        set(
            &mut world,
            &json!({ "entity": id, "real_size_mm": [500.0, 500.0] }),
        )
        .expect("same");
        assert!(Arc::ptr_eq(
            &held,
            &world.get::<MeshRenderer>(e).expect("renderer").material
        ));

        let cleared = set(&mut world, &json!({ "entity": id, "real_size_mm": Value::Null })).expect("clear");
        assert_eq!(cleared["after"]["real_size_mm"], Value::Null);
        assert_eq!(cleared["after"]["world_uv_scale"], Value::Null);
    }

    #[test]
    fn height_map_reports_16bit_and_8bit_precision() {
        let mat16 = CpuMaterial {
            height_map_16: Some(LabHeight16 {
                width: 4,
                height: 4,
                samples: vec![32_768; 16],
            }),
            ..CpuMaterial::default()
        };
        let (world16, e16, _) = world_with_mesh(mat16);
        let got16 = get(&world16, &json!({ "entity": e16.to_bits() })).expect("get 16");
        assert_eq!(got16["height_map"]["present"], true);
        assert_eq!(got16["height_map"]["bit_depth"], 16);
        assert_eq!(got16["height_map"]["width"], 4);

        let mat8 = CpuMaterial {
            height_map: Some(LabTexture {
                width: 2,
                height: 2,
                rgba: vec![128; 16],
            }),
            ..CpuMaterial::default()
        };
        let (world8, e8, _) = world_with_mesh(mat8);
        let got8 = get(&world8, &json!({ "entity": e8.to_bits() })).expect("get 8");
        assert_eq!(got8["height_map"]["present"], true);
        assert_eq!(got8["height_map"]["bit_depth"], 8);
    }

    #[test]
    fn bad_params_are_rejected_without_mutating_material() {
        let (mut world, e, shared) = world_with_mesh(CpuMaterial::default());
        let id = e.to_bits();
        for bad in [
            json!({ "entity": id }),
            json!({ "entity": id, "real_size_mm": 500.0 }),
            json!({ "entity": id, "real_size_mm": [500.0] }),
            json!({ "entity": id, "real_size_mm": [0.0, 500.0] }),
            json!({ "entity": id, "real_size_mm": [-10.0, 500.0] }),
            json!({ "entity": id, "real_size_mm": [1.0e39, 500.0] }),
            json!({ "entity": id, "real_size_mm": ["500", "500"] }),
        ] {
            let err = set(&mut world, &bad).expect_err("reject invalid params");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
            assert!(Arc::ptr_eq(
                &shared,
                &world.get::<MeshRenderer>(e).expect("mesh").material
            ));
        }
        assert!(get(&world, &json!({ "entity": 12345 })).is_err());
    }
}
