// SPDX-License-Identifier: MPL-2.0
//! Agent methods for runtime weathering (`book/agents/weathering.md`, ADR-16670):
//! `material.get_weathering` reads how worn a mesh entity is, what its material binds for it (the
//! weathering mask, the bent-normal map) and what the renderer did with weathered draws in the last
//! frame; `material.set_weathering` edits the entity's scalars.
//!
//! The scalars go on the entity ([`Weathering`]), not on the material, so entities that share one
//! age apart. Without the component an entity shows its material's own scalars.

use regia_app::prelude::*;
use regia_render::{CpuMaterial, MeshRenderer, Weathering};
use serde_json::{Map, Value, json};

use crate::protocol::RpcError;
use crate::scene::entity_from;

fn mesh_entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = entity_from(params)?;
    if world.get::<MeshRenderer>(entity).is_none() {
        return Err(RpcError::not_found(
            format!("entity {} has no MeshRenderer", entity.to_bits()),
            "weathering goes on a mesh entity: pick one from scene.query_entities",
        ));
    }
    Ok(entity)
}

/// Why this material's own fields keep the forward pass from weathering it (`null` when they do
/// not). Instance and frame state (mask decals, a lightmap, an x-ray override, scattering in a
/// profile that asks for it, an opaque draw on a Mobile lite tier) is not visible here: the last
/// frame's `renderer.unsupported` counts those draws.
fn unsupported(material: &CpuMaterial) -> Value {
    if material.surface_graph.is_some() {
        json!("material_graph")
    } else if material.transmission > 0.0 {
        json!("transmissive")
    } else if material.thin_film.is_on() {
        json!("thin_film")
    } else {
        Value::Null
    }
}

fn scalars_json(w: Weathering) -> Value {
    json!({ "wear": w.wear, "dirt": w.dirt, "age": w.age })
}

fn image_size(image: Option<(u32, u32)>) -> Value {
    image.map_or(Value::Null, |(w, h)| json!([w, h]))
}

/// What one material binds and how an entity with the scalars `own` shows it.
pub(crate) fn weathering_json(material: &CpuMaterial, own: Option<Weathering>) -> Value {
    let reason = unsupported(material);
    let factors = material.weathering;
    let shown = own.unwrap_or_else(|| factors.scalars());
    let masked = material.weathering_mask.is_some();
    let bent = material.bent_normal_map.is_some();
    json!({
        "wear": shown.wear,
        "dirt": shown.dirt,
        "age": shown.age,
        "overridden": own.is_some(),
        "active": masked && reason.is_null(),
        "unsupported": if masked || bent { reason.clone() } else { Value::Null },
        "material": scalars_json(factors.scalars()),
        "mask": image_size(material.weathering_mask.as_ref().map(|t| (t.width, t.height))),
        "worn": {
            "metal_color": factors.worn.metal_color,
            "grime_color": factors.worn.grime_color,
            "dust_color": factors.worn.dust_color,
            "worn_roughness": factors.worn.worn_roughness,
            "grime_roughness": factors.worn.grime_roughness,
            "dust_roughness": factors.worn.dust_roughness,
        },
        "bent_normal": {
            "map": image_size(material.bent_normal_map.as_ref().map(|t| (t.width, t.height))),
            "active": bent && reason.is_null(),
            "has_occlusion_map": material.occlusion_map.is_some(),
        },
    })
}

fn entity_json(world: &World, entity: Entity) -> Result<Value, RpcError> {
    let renderer = world
        .get::<MeshRenderer>(entity)
        .ok_or_else(|| RpcError::not_found("mesh renderer vanished", "retry"))?;
    let own = world.get::<Weathering>(entity).copied();
    Ok(weathering_json(&renderer.material, own))
}

/// `material.get_weathering { entity }`: the entity's weathering, its material's maps, and the last
/// frame's `renderer` counts (`null` without a renderer).
pub fn get(world: &World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let mut out = entity_json(world, entity)?;
    if let Value::Object(map) = &mut out {
        map.insert("entity".into(), json!(entity.to_bits()));
        let stats = world
            .get_resource::<regia_render::RuntimeRenderer>()
            .map_or(Value::Null, |r| {
                let s = r.0.weathering_stats();
                json!({
                    "materials": s.materials,
                    "instances": s.instances,
                    "gpu_entries": s.gpu_entries,
                    "drawn": s.drawn,
                    "fallback": s.fallback,
                    "unsupported": s.unsupported,
                    "blocks_created": s.blocks_created,
                    "block_writes": s.block_writes,
                })
            });
        map.insert("renderer".into(), stats);
    }
    Ok(out)
}

fn scalar(params: &Map<String, Value>, field: &str, current: f32) -> Result<f32, RpcError> {
    match params.get(field) {
        None => Ok(current),
        Some(v) => v
            .as_f64()
            .filter(|v| (0.0..=1.0).contains(v))
            .map(|v| v as f32)
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a number in 0..=1"))),
    }
}

/// `material.set_weathering { entity, wear?, dirt?, age?, remove? }`: sets the entity's own scalars
/// and returns `{ entity, before, after }` (each as in [`get`], without the renderer's counts). An
/// omitted field keeps the value the entity shows now, which is the material's until the first
/// edit. `remove: true` drops the entity's scalars and shows the material's again.
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = mesh_entity(world, params)?;
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
    let before = entity_json(world, entity)?;
    if crate::params::opt_bool(params, "remove")? == Some(true) {
        if ["wear", "dirt", "age"].iter().any(|f| object.contains_key(*f)) {
            return Err(RpcError::invalid_params(
                "`remove` drops the entity's scalars: send it without `wear`, `dirt` and `age`",
            ));
        }
        world.entity_mut(entity).remove::<Weathering>();
    } else {
        let current = match world.get::<Weathering>(entity) {
            Some(own) => *own,
            None => world
                .get::<MeshRenderer>(entity)
                .map_or_else(Weathering::default, |r| r.material.weathering.scalars()),
        };
        let edited = Weathering {
            wear: scalar(object, "wear", current.wear)?,
            dirt: scalar(object, "dirt", current.dirt)?,
            age: scalar(object, "age", current.age)?,
        };
        if world.get::<Weathering>(entity) != Some(&edited) {
            world.entity_mut(entity).insert(edited);
        }
    }
    let after = entity_json(world, entity)?;
    Ok(json!({ "entity": entity.to_bits(), "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{CpuMesh, LabTexture, LabVertex, WeatheringFactors};
    use std::sync::Arc;

    fn texture() -> LabTexture {
        LabTexture {
            width: 2,
            height: 1,
            rgba: vec![255; 8],
        }
    }

    fn masked() -> CpuMaterial {
        CpuMaterial {
            weathering: WeatheringFactors {
                wear: 0.25,
                ..WeatheringFactors::OFF
            },
            weathering_mask: Some(texture()),
            ..CpuMaterial::default()
        }
    }

    fn world_with_mesh(material: CpuMaterial) -> (World, Entity, Arc<CpuMaterial>) {
        let mut world = World::new();
        let shared = Arc::new(material);
        let vertices = vec![LabVertex::from_pos_normal_uv([0.0; 3], [0.0, 1.0, 0.0], [0.0; 2]); 3];
        let mesh = Arc::new(CpuMesh {
            vertices,
            indices: vec![0, 1, 2],
        });
        let entity = world.spawn(MeshRenderer::new(mesh, shared.clone())).id();
        (world, entity, shared)
    }

    #[test]
    fn set_ages_the_entity_and_leaves_the_shared_material() {
        let (mut world, e, shared) = world_with_mesh(masked());
        let id = e.to_bits();
        let got = get(&world, &json!({ "entity": id })).expect("get");
        assert_eq!(got["wear"], 0.25, "the material's own");
        assert_eq!(got["overridden"], false);
        assert_eq!(got["active"], true);
        assert_eq!(got["mask"], json!([2, 1]));
        assert_eq!(got["bent_normal"]["map"], Value::Null);
        assert_eq!(got["renderer"], Value::Null);
        let out = set(&mut world, &json!({ "entity": id, "dirt": 0.5 })).expect("set");
        assert_eq!(out["before"]["overridden"], false);
        assert_eq!(out["after"]["overridden"], true);
        assert_eq!(out["after"]["dirt"], 0.5);
        assert_eq!(out["after"]["wear"], 0.25, "omitted fields keep what shows");
        assert_eq!(out["after"]["material"]["dirt"], 0.0);
        let held = &world.get::<MeshRenderer>(e).expect("renderer").material;
        assert!(Arc::ptr_eq(held, &shared), "the material is not copied");
        let out = set(&mut world, &json!({ "entity": id, "remove": true })).expect("remove");
        assert_eq!(out["after"]["overridden"], false);
        assert_eq!(out["after"]["dirt"], 0.0);
        assert!(world.get::<Weathering>(e).is_none());
    }

    #[test]
    fn inspection_names_the_bent_normal_and_what_cannot_weather() {
        let (world, e, _) = world_with_mesh(CpuMaterial {
            bent_normal_map: Some(texture()),
            ..CpuMaterial::default()
        });
        let got = get(&world, &json!({ "entity": e.to_bits() })).expect("get");
        assert_eq!(got["active"], false, "no mask");
        assert_eq!(got["mask"], Value::Null);
        assert_eq!(got["bent_normal"]["map"], json!([2, 1]));
        assert_eq!(got["bent_normal"]["active"], true);
        assert_eq!(got["bent_normal"]["has_occlusion_map"], false);
        let (world, e, _) = world_with_mesh(CpuMaterial {
            transmission: 0.5,
            ..masked()
        });
        let got = get(&world, &json!({ "entity": e.to_bits() })).expect("get");
        assert_eq!(got["active"], false);
        assert_eq!(got["unsupported"], "transmissive");
    }

    #[test]
    fn bad_params_are_rejected_and_change_nothing() {
        let (mut world, e, _) = world_with_mesh(masked());
        let id = e.to_bits();
        for bad in [
            json!({ "entity": id, "wear": 1.5 }),
            json!({ "entity": id, "dirt": -0.1 }),
            json!({ "entity": id, "age": "old" }),
            json!({ "entity": id, "age": null }),
            json!({ "entity": id, "remove": 1 }),
            json!({ "entity": id, "remove": true, "wear": 0.5 }),
        ] {
            let err = set(&mut world, &bad).expect_err("rejected");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{bad}");
        }
        assert!(world.get::<Weathering>(e).is_none());
        assert!(get(&world, &json!({})).is_err());
        assert!(get(&world, &json!({ "entity": 4_294_967_301u64 })).is_err());
    }
}
