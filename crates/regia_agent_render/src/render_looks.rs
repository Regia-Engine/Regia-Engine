// SPDX-License-Identifier: MPL-2.0
//! Runtime blend order and local-light looks (ADR-11038).
use crate::protocol::RpcError;
use regia_app::prelude::*;
use regia_render::{
    MeshRenderer, PointLight, PointLightFalloff, RenderOverride, SpotLight, SpotLightLobes, UnlitFog,
};
use serde_json::{Value, json};

fn entity(world: &World, params: &Value) -> Result<Entity, RpcError> {
    let entity = crate::scene::entity_from(params)?;
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            "entity does not exist",
            "use scene.query_entities",
        ));
    }
    Ok(entity)
}
fn rgb(value: &Value) -> Result<[f32; 3], RpcError> {
    let Some(values) = value.as_array().filter(|v| v.len() == 3) else {
        return Err(RpcError::invalid_params(
            "color must be three finite nonnegative numbers in 0..=1e6",
        ));
    };
    let mut out = [0.0; 3];
    for (dst, value) in out.iter_mut().zip(values) {
        let Some(v) = value
            .as_f64()
            .filter(|v| v.is_finite() && (0.0..=1e6).contains(v))
        else {
            return Err(RpcError::invalid_params(
                "color must be three finite nonnegative numbers in 0..=1e6",
            ));
        };
        *dst = v as f32;
    }
    Ok(out)
}
fn row(world: &World, entity: Entity) -> Value {
    let lobes = world.get::<SpotLightLobes>(entity).map(|s| json!({
        "diffuse_color": s.diffuse_color, "specular_color": s.specular_color, "cone_falloff": s.cone_falloff
    }));
    let falloff = match world.get::<PointLightFalloff>(entity) {
        Some(PointLightFalloff::Polynomial {
            coefficients,
            reference_distance,
        }) => json!({
            "mode": "polynomial", "coefficients": coefficients, "reference_distance": reference_distance
        }),
        _ => json!({ "mode": "physical" }),
    };
    // `UnlitFog` puts an unlit surface through the fog like a lit one, so it reports the lit modes.
    let unlit_fog = world.get::<UnlitFog>(entity).is_some();
    let fog_mode = world.get::<MeshRenderer>(entity).map(|r| {
        if !r.material.fog || (r.material.unlit && !unlit_fog) {
            "off"
        } else if r.material.alpha_mode == regia_render::ALPHA_ADDITIVE {
            "extinction_only"
        } else {
            "full"
        }
    });
    json!({ "entity": entity.to_bits(), "sort_bias": regia_render::resolve_render_override(world, entity).map_or(0, |o| o.sort_bias),
        "spot_lobes": lobes, "point_falloff": falloff, "fog_mode": fog_mode, "unlit_fog": unlit_fog })
}

#[doc(hidden)]
pub fn get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    Ok(row(world, entity(world, params)?))
}
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = entity(world, params)?;
    crate::scene::require_not_feed_owned(world, entity)?;
    let sort = crate::params::opt_i64(params, "sort_bias")?
        .map(|v| {
            i32::try_from(v)
                .map_err(|_| RpcError::invalid_params("sort_bias must be a signed 32-bit integer"))
        })
        .transpose()?;
    let lobes = match params.get("spot_lobes") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => {
            if world.get::<SpotLight>(entity).is_none() {
                return Err(RpcError::invalid_params("spot_lobes needs a SpotLight"));
            }
            let current = world.get::<SpotLightLobes>(entity).copied().unwrap_or_else(|| {
                let color = world
                    .get::<SpotLight>(entity)
                    .map_or([1.0; 3], |light| light.color);
                SpotLightLobes {
                    diffuse_color: color,
                    specular_color: color,
                    cone_falloff: 1.0,
                }
            });
            if !value.is_object() {
                return Err(RpcError::invalid_params("spot_lobes must be an object or null"));
            }
            let next = SpotLightLobes {
                diffuse_color: value
                    .get("diffuse_color")
                    .map(rgb)
                    .transpose()?
                    .unwrap_or(current.diffuse_color),
                specular_color: value
                    .get("specular_color")
                    .map(rgb)
                    .transpose()?
                    .unwrap_or(current.specular_color),
                cone_falloff: crate::params::opt_f64(value, "cone_falloff")?
                    .map_or(current.cone_falloff, |v| v as f32),
            };
            if !next.is_valid() {
                return Err(RpcError::invalid_params(
                    "cone_falloff must be finite in 0..=128; RGB in 0..=1e6",
                ));
            }
            Some(Some(next))
        }
    };
    let falloff = match params.get("point_falloff") {
        None => None,
        Some(Value::Null) => Some(PointLightFalloff::Physical),
        Some(value) => {
            if world.get::<PointLight>(entity).is_none() {
                return Err(RpcError::invalid_params("point_falloff needs a PointLight"));
            }
            if !value.is_object() {
                return Err(RpcError::invalid_params(
                    "point_falloff must be an object or null",
                ));
            }
            let coefficients = value
                .get("coefficients")
                .ok_or_else(|| RpcError::invalid_params("coefficients required"))?;
            let next = PointLightFalloff::Polynomial {
                coefficients: rgb(coefficients)?,
                reference_distance: crate::params::opt_f64(value, "reference_distance")?.unwrap_or(1.0)
                    as f32,
            };
            if next.packed()[3] == 0.0 {
                return Err(RpcError::invalid_params(
                    "polynomial needs a positive coefficient and reference_distance in 0.0001..=1e6",
                ));
            }
            Some(next)
        }
    };
    let unlit_fog = crate::params::opt_bool(params, "unlit_fog")?;
    // Validate the complete request before any write.
    if let Some(unlit_fog) = unlit_fog {
        if unlit_fog {
            world.entity_mut(entity).insert(UnlitFog);
        } else {
            world.entity_mut(entity).remove::<UnlitFog>();
        }
    }
    if let Some(sort_bias) = sort {
        let mut over = world
            .get::<RenderOverride>(entity)
            .copied()
            .or_else(|| regia_render::resolve_render_override(world, entity))
            .unwrap_or_default();
        over.sort_bias = sort_bias;
        world.entity_mut(entity).insert(over);
    }
    if let Some(lobes) = lobes {
        match lobes {
            Some(value) => {
                world.entity_mut(entity).insert(value);
            }
            None => {
                world.entity_mut(entity).remove::<SpotLightLobes>();
            }
        }
    }
    if let Some(falloff) = falloff {
        if falloff == PointLightFalloff::Physical {
            world.entity_mut(entity).remove::<PointLightFalloff>();
        } else {
            world.entity_mut(entity).insert(falloff);
        }
    }
    Ok(row(world, entity))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_spot_edit_starts_from_authored_colors() {
        let mut world = World::new();
        let entity = world
            .spawn(SpotLight {
                color: [0.3, 0.4, 0.5],
                ..SpotLight::default()
            })
            .id();
        let result = set(
            &mut world,
            &json!({"entity":entity.to_bits(), "spot_lobes":{"cone_falloff":2}}),
        )
        .expect("cone edit");
        let lobes = world.get::<SpotLightLobes>(entity).expect("lobes");
        assert_eq!(lobes.diffuse_color, [0.3, 0.4, 0.5]);
        assert_eq!(lobes.specular_color, [0.3, 0.4, 0.5]);
        assert_eq!(result["spot_lobes"]["cone_falloff"], 2.0);
        let hard = set(
            &mut world,
            &json!({"entity":entity.to_bits(), "spot_lobes":{"cone_falloff":0}}),
        )
        .expect("hard cone");
        assert_eq!(hard["spot_lobes"]["cone_falloff"], 0.0);
    }

    #[test]
    fn unlit_fog_round_trips_and_reports_the_lit_fog_mode() {
        let mut world = World::new();
        let material = regia_render::CpuMaterial {
            unlit: true,
            ..regia_render::CpuMaterial::default()
        };
        let mesh = std::sync::Arc::new(regia_render::CpuMesh {
            vertices: vec![],
            indices: vec![],
        });
        let entity = world
            .spawn(MeshRenderer::new(mesh, std::sync::Arc::new(material)))
            .id();
        let before = get(&mut world, &json!({"entity":entity.to_bits()})).expect("get");
        assert_eq!(before["unlit_fog"], false);
        assert_eq!(before["fog_mode"], "off");
        let on = set(&mut world, &json!({"entity":entity.to_bits(), "unlit_fog":true})).expect("on");
        assert!(world.get::<UnlitFog>(entity).is_some());
        assert_eq!(on["unlit_fog"], true);
        assert_eq!(on["fog_mode"], "full");
        assert!(set(&mut world, &json!({"entity":entity.to_bits(), "unlit_fog":1})).is_err());
        assert!(world.get::<UnlitFog>(entity).is_some());
        let off = set(&mut world, &json!({"entity":entity.to_bits(), "unlit_fog":false})).expect("off");
        assert!(world.get::<UnlitFog>(entity).is_none());
        assert_eq!(off["fog_mode"], "off");
    }

    #[test]
    fn sort_edit_preserves_the_inherited_appearance() {
        let mut world = World::new();
        let parent = world.spawn(RenderOverride::tinted([0.2, 0.3, 0.4, 1.0])).id();
        let child = world.spawn(ChildOf(parent)).id();
        set(&mut world, &json!({"entity":child.to_bits(), "sort_bias":-1})).expect("sort edit");
        let over = world.get::<RenderOverride>(child).expect("override");
        assert_eq!(over.tint, Some([0.2, 0.3, 0.4, 1.0]));
        assert_eq!(over.sort_bias, -1);
    }

    #[test]
    fn looks_edits_are_atomic_and_round_trip() {
        let mut world = World::new();
        let entity = world.spawn((PointLight::default(), SpotLight::default())).id();
        let params = json!({ "entity": entity.to_bits(), "sort_bias": -10,
            "spot_lobes": { "diffuse_color": [1,0,0], "specular_color": [0,0,1], "cone_falloff": 2 },
            "point_falloff": { "coefficients": [0,1,0], "reference_distance": 2 } });
        let result = set(&mut world, &params).expect("set");
        assert_eq!(result["sort_bias"], -10);
        assert_eq!(result["spot_lobes"]["specular_color"], json!([0.0, 0.0, 1.0]));
        assert_eq!(
            result,
            get(&mut world, &json!({"entity":entity.to_bits()})).expect("get")
        );
        assert!(
            set(
                &mut world,
                &json!({ "entity":entity.to_bits(), "sort_bias": 20,
            "spot_lobes": { "cone_falloff": -1 } })
            )
            .is_err()
        );
        assert_eq!(
            world.get::<RenderOverride>(entity).expect("override").sort_bias,
            -10
        );
        assert!(
            set(
                &mut world,
                &json!({ "entity":entity.to_bits(), "point_falloff": { "coefficients":[0,0,0] } })
            )
            .is_err()
        );
        let reset = set(
            &mut world,
            &json!({ "entity":entity.to_bits(), "sort_bias":0,
            "spot_lobes":null, "point_falloff":null }),
        )
        .expect("reset");
        assert_eq!(reset["spot_lobes"], Value::Null);
        assert_eq!(reset["point_falloff"]["mode"], "physical");
        assert!(world.get::<PointLightFalloff>(entity).is_none());
    }
}
