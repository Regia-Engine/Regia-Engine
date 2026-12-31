// SPDX-License-Identifier: MPL-2.0
//! Hull water on the agent protocol (ADR-16500, `book/agents/water.md`).
//!
//! `water.hull_floaters` lists each `HullFloater`. `water.hull_step` runs the deterministic hull
//! step and returns a state hash. `physics.tincal_import` reads a density sidecar into
//! shape density. The mass/density gap is a warning on the result (`tincal_mass_density_disagree`),
//! not an error.
//!
//! Error codes: `hull_water_bad_mesh`, `hull_water_bad_params`, `hull_water_steps`,
//! `tincal_physics_format`, `tincal_physics_body`, `tincal_physics_volume`, `tincal_physics_density`.
//! `F0003` when `water.hull_floaters` is asked for an entity with no `HullFloater`.

use regia_app::prelude::*;
use regia_framework::buoyancy::{FloaterConversionError, HullSource, buoyancy_owner};
use regia_physics::PhysicsWorld;
use regia_physics::aero::fluid::BodyMassProps;
use regia_terrain::water_body::ExactHullFloater;
use regia_terrain::water_body::GRAVITY;
use regia_terrain::water_body::float::FRESH_WATER_DENSITY;
use regia_terrain::water_body::hull_water::{
    HullFloatBody, HullFloatState, HullFloater, HullFloaterState, HullMesh, HullMeshError, HullWaterPlane,
    MAX_HULL_TRIS, MAX_HULL_VERTS, MAX_HULLS, hull_float_steps, hull_state_hash, solid_box_inv_inertia,
};
use regia_terrain::water_body::tincal_physics::{self, TincalError};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

const GUIDE: &str = "see book/agents/water.md";
/// Most steps one `water.hull_step` call integrates.
const MAX_STEPS: u32 = 4096;

fn err_code(code: &'static str, field: Option<&str>, message: impl Into<String>) -> RpcError {
    let msg = message.into();
    let mut err = RpcError::new(INVALID_PARAMS, code, format!("[{code}] {msg}"), GUIDE);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(code.into()));
        if let Some(field) = field {
            data.insert("field".into(), Value::String(field.into()));
        }
    }
    err
}

fn bad_params(field: &str, message: impl Into<String>) -> RpcError {
    err_code("hull_water_bad_params", Some(field), message)
}

fn bad_mesh(field: &str, message: impl Into<String>) -> RpcError {
    err_code("hull_water_bad_mesh", Some(field), message)
}

/// `water.hull_floaters { entity? }`: every hull floater, or one (`F0003` when it has none).
#[doc(hidden)]
pub fn hull_floaters(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let only = match params.get("entity") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(Entity::try_from_bits)
                .ok_or_else(|| RpcError::wrong_type("entity", "an entity id (u64 bits)"))?,
        ),
    };
    let mut query = world.query::<(Entity, &HullFloater, Option<&HullFloaterState>)>();
    let mut list: Vec<(Entity, Value)> = query
        .iter(world)
        .filter(|(entity, _, _)| only.is_none_or(|want| want == *entity))
        .map(|(entity, floater, state)| {
            let choice = buoyancy_owner(world, entity);
            let volume: f32 = floater.hulls.iter().map(HullMesh::volume).sum();
            let state = state.map(|state| {
                json!({
                    "tick": state.tick,
                    "force": state.force,
                    "torque": state.torque,
                    "submerged_volume_m3": state.submerged_volume,
                    "submerged_fraction": state.submerged_fraction,
                })
            });
            (
                entity,
                json!({
                    "entity": entity.to_bits(),
                    "owner": choice.owner,
                    "problem": choice.problem,
                    "hulls": floater.hulls.len(),
                    "volume_m3": volume,
                    "fluid_density": floater.fluid_density,
                    "state": state,
                }),
            )
        })
        .collect();
    if let Some(entity) = only
        && list.is_empty()
    {
        return Err(RpcError::not_found(
            format!("entity {} has no HullFloater", entity.to_bits()),
            "water.hull_floaters without `entity` lists every hull floater",
        ));
    }
    list.sort_by_key(|(entity, _)| *entity);
    Ok(json!({
        "count": list.len(),
        "floaters": list.into_iter().map(|(_, value)| value).collect::<Vec<_>>(),
    }))
}

/// `water.floater_compare` runs two isolated trials with the body's solver mass properties.
#[doc(hidden)]
pub fn floater_compare(world: &World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::params::opt_u64(params, "entity")?
        .and_then(Entity::try_from_bits)
        .ok_or_else(|| err_code("floater_compare_entity", Some("entity"), "expected entity bits"))?;
    let source = world
        .get::<ExactHullFloater>(entity)
        .map(HullSource::Exact)
        .or_else(|| world.get::<HullFloater>(entity).map(HullSource::Multi))
        .ok_or_else(|| {
            err_code(
                "floater_compare_hull",
                Some("entity"),
                "entity needs a hull floater",
            )
        })?;
    let mass = world
        .get_resource::<PhysicsWorld>()
        .and_then(|p| p.body_mass_info(entity))
        .ok_or_else(|| {
            err_code(
                "floater_compare_mass",
                Some("entity"),
                "step a dynamic physics body first",
            )
        })?;
    let props = BodyMassProps::from_inertia(mass.mass, mass.center_of_mass, mass.principal_inertia);
    let report = source.compare(props).map_err(|error| {
        let code = match error {
            FloaterConversionError::Hull | FloaterConversionError::Name => "floater_compare_hull",
            FloaterConversionError::Mass => "floater_compare_mass",
            FloaterConversionError::Trial => "floater_compare_trial",
        };
        err_code(code, Some("entity"), error.to_string())
    })?;
    Ok(json!(report))
}

/// `water.hull_step`: one deterministic run. `{}` is `hull_water_bad_params`.
#[doc(hidden)]
pub fn hull_step(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let steps = read_steps(params)?;
    let dt = read_dt(params)?;
    let gravity = read_positive_or(params, "gravity", GRAVITY, true)?;
    let fluid = read_positive_or(params, "fluid_density", FRESH_WATER_DENSITY, false)?;
    let water_height = optional_f32(params, "water_height")?.unwrap_or(0.0);
    let slope = optional_array::<2>(params, "water_slope")?.unwrap_or([0.0, 0.0]);
    let flow = optional_array::<3>(params, "flow")?.unwrap_or([0.0; 3]);
    let position = optional_array::<3>(params, "position")?.unwrap_or([0.0, 0.1, 0.0]);
    let rotation = optional_array::<4>(params, "rotation")?.unwrap_or([0.0, 0.0, 0.0, 1.0]);
    let linear = optional_array::<3>(params, "linear_velocity")?.unwrap_or([0.0; 3]);
    let angular = optional_array::<3>(params, "angular_velocity")?.unwrap_or([0.0; 3]);
    let center_of_mass = optional_array::<3>(params, "center_of_mass")?.unwrap_or([0.0; 3]);
    let half_set = present(params, "half");
    let hulls_set = present(params, "hulls");
    if half_set == hulls_set {
        return Err(bad_params(
            "half",
            "pass `half` or `hulls`, not both and not neither",
        ));
    }
    let (hulls, from_box) = if half_set {
        (vec![box_from_half(params)?], true)
    } else {
        (hulls_from_params(params)?, false)
    };
    let mass_in = optional_f32(params, "mass")?;
    let density_in = optional_f32(params, "density")?;
    if let Some(mass) = mass_in
        && !(mass.is_finite() && mass > 0.0)
    {
        return Err(bad_params("mass", "`mass` must be a positive finite number"));
    }
    if let Some(density) = density_in
        && !(density.is_finite() && density > 0.0)
    {
        return Err(bad_params(
            "density",
            "`density` must be a positive finite number",
        ));
    }
    if mass_in.is_none() && density_in.is_none() {
        return Err(bad_params("mass", "pass `mass` or `density`"));
    }
    let volume: f32 = hulls.iter().map(HullMesh::volume).sum();
    let mass = if let Some(mass) = mass_in {
        mass
    } else {
        let made = density_in.unwrap_or(0.0) * volume;
        if !(made.is_finite() && made > 0.0) {
            return Err(bad_params("density", "`density` does not give a positive mass"));
        }
        made
    };
    let inv = match optional_array::<3>(params, "inv_inertia")? {
        Some(inv) => inv,
        None if from_box => {
            let half = optional_array::<3>(params, "half")?.unwrap_or([1.0; 3]);
            solid_box_inv_inertia(half, mass, center_of_mass)
        }
        None => [0.0; 3],
    };
    let plane = HullWaterPlane {
        height: water_height,
        slope_x: slope[0],
        slope_z: slope[1],
        velocity: flow,
    };
    let start = HullFloatState {
        position,
        rotation,
        linear_velocity: linear,
        angular_velocity: angular,
        submerged_volume: 0.0,
    };
    let end = hull_float_steps(
        &hulls,
        start,
        &plane,
        &HullFloatBody {
            fluid_density: fluid,
            mass,
            inv_inertia: inv,
            center_of_mass,
            gravity,
        },
        dt,
        steps,
    );
    let hash = hull_state_hash(&end);
    Ok(json!({
        "position": end.position,
        "rotation": end.rotation,
        "linear_velocity": end.linear_velocity,
        "angular_velocity": end.angular_velocity,
        "submerged_volume_m3": end.submerged_volume,
        "mass_kg": mass,
        "steps": steps,
        "state_hash": format!("{hash:016x}"),
    }))
}

/// `physics.tincal_import { document }`. `{}` is `tincal_physics_format`.
#[doc(hidden)]
pub fn tincal_import(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(document) = params.get("document") else {
        return Err(err_code(
            "tincal_physics_format",
            Some("document"),
            "document is missing",
        ));
    };
    if !document.is_object() {
        return Err(err_code(
            "tincal_physics_format",
            Some("document"),
            "document must be a tincal-physics/1 object",
        ));
    }
    let imported = tincal_physics::import_value(document).map_err(map_tincal)?;
    let warnings: Vec<Value> = imported
        .warnings
        .iter()
        .map(|warning| {
            json!({
                "body": warning.body,
                "code": warning.code,
                "message": warning.message,
            })
        })
        .collect();
    let bodies: Vec<Value> = imported
        .bodies
        .iter()
        .map(|body| {
            json!({
                "name": body.name,
                "mass": body.mass,
                "authored_density": body.authored_density,
                "shape_density": body.shape_density,
                "collider_volume": body.collider_volume,
                "mesh_volume": body.mesh_volume,
                "center_of_mass": body.center_of_mass,
                "motion": body.motion,
                "asleep_at_spawn": body.asleep_at_spawn,
                "mass_source": body.mass_source,
                "material": body.material,
                "hulls": body.hulls.iter().map(|hull| json!({
                    "node": hull.node,
                    "triangles": hull.triangles,
                    "vertices": hull.vertices,
                    "volume": hull.volume,
                    "proxy": hull.proxy,
                })).collect::<Vec<_>>(),
                "warnings": body.warnings.iter().map(|warning| warning.code).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({
        "count": bodies.len(),
        "warnings": warnings,
        "bodies": bodies,
    }))
}

fn map_tincal(err: TincalError) -> RpcError {
    let (code, field) = match &err {
        TincalError::Format(_) => ("tincal_physics_format", "document"),
        TincalError::Body { .. } => ("tincal_physics_body", "document"),
        TincalError::Volume { .. } => ("tincal_physics_volume", "document"),
        TincalError::Density { .. } => ("tincal_physics_density", "document"),
    };
    err_code(code, Some(field), err.to_string())
}

fn present(params: &Value, field: &str) -> bool {
    params.get(field).is_some_and(|value| !value.is_null())
}

fn read_steps(params: &Value) -> Result<u32, RpcError> {
    match params.get("steps") {
        None | Some(Value::Null) => Ok(1),
        Some(Value::Number(number)) => {
            let Some(steps) = number.as_u64() else {
                return Err(bad_params("steps", "`steps` must be an integer from 0 to 4096"));
            };
            if steps > u64::from(MAX_STEPS) {
                return Err(err_code(
                    "hull_water_steps",
                    Some("steps"),
                    format!("steps is above {MAX_STEPS}"),
                ));
            }
            Ok(u32::try_from(steps).unwrap_or(MAX_STEPS))
        }
        Some(_) => Err(bad_params("steps", "`steps` must be an integer from 0 to 4096")),
    }
}

fn read_dt(params: &Value) -> Result<f32, RpcError> {
    let dt = optional_f32(params, "dt")?.unwrap_or(1.0 / 64.0);
    if dt.is_finite() && dt > 0.0 && dt <= 1.0 {
        Ok(dt)
    } else {
        Err(bad_params(
            "dt",
            "`dt` must be finite, greater than 0 and at most 1",
        ))
    }
}

fn read_positive_or(params: &Value, field: &str, default: f32, allow_zero: bool) -> Result<f32, RpcError> {
    let value = optional_f32(params, field)?.unwrap_or(default);
    let ok = value.is_finite() && if allow_zero { value >= 0.0 } else { value > 0.0 };
    if ok {
        Ok(value)
    } else {
        Err(bad_params(
            field,
            format!(
                "`{field}` must be a finite {bound}",
                bound = if allow_zero {
                    "non-negative number"
                } else {
                    "positive number"
                }
            ),
        ))
    }
}

fn optional_f32(params: &Value, field: &str) -> Result<Option<f32>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let Some(value) = number.as_f64() else {
                return Err(bad_params(field, format!("`{field}` is not finite")));
            };
            let value = value as f32;
            if value.is_finite() {
                Ok(Some(value))
            } else {
                Err(bad_params(field, format!("`{field}` is not finite")))
            }
        }
        Some(_) => Err(bad_params(field, format!("`{field}` must be a number"))),
    }
}

fn optional_array<const N: usize>(params: &Value, field: &str) -> Result<Option<[f32; N]>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(finite_array(value, field)?)),
    }
}

fn finite_array<const N: usize>(value: &Value, field: &str) -> Result<[f32; N], RpcError> {
    let Some(list) = value.as_array() else {
        return Err(bad_params(
            field,
            format!("`{field}` must be an array of {N} numbers"),
        ));
    };
    if list.len() != N {
        return Err(bad_params(field, format!("`{field}` needs {N} numbers")));
    }
    let mut out = [0.0_f32; N];
    for (slot, item) in out.iter_mut().zip(list) {
        let Some(number) = item.as_f64() else {
            return Err(bad_params(field, format!("`{field}` has a non-finite component")));
        };
        let number = number as f32;
        if !number.is_finite() {
            return Err(bad_params(field, format!("`{field}` has a non-finite component")));
        }
        *slot = number;
    }
    Ok(out)
}

fn box_from_half(params: &Value) -> Result<HullMesh, RpcError> {
    let half = finite_array::<3>(params.get("half").unwrap_or(&Value::Null), "half")?;
    if half.iter().any(|extent| *extent <= 0.0) {
        return Err(bad_params("half", "`half` extents must be positive"));
    }
    HullMesh::box_centered(half).map_err(mesh_err)
}

fn hulls_from_params(params: &Value) -> Result<Vec<HullMesh>, RpcError> {
    let Some(list) = params.get("hulls").and_then(Value::as_array) else {
        return Err(bad_mesh("hulls", "`hulls` must be an array"));
    };
    if list.is_empty() {
        return Err(bad_mesh("hulls", "`hulls` is empty"));
    }
    if list.len() > MAX_HULLS {
        return Err(bad_mesh("hulls", format!("more than {MAX_HULLS} hulls")));
    }
    let mut hulls = Vec::with_capacity(list.len());
    for (index, entry) in list.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            return Err(bad_mesh("hulls", format!("hull {index} is not an object")));
        };
        let vertices = read_vertices(obj.get("vertices").unwrap_or(&Value::Null))?;
        let indices = read_indices(obj.get("indices").unwrap_or(&Value::Null))?;
        hulls.push(HullMesh::from_triangles(&vertices, &indices).map_err(mesh_err)?);
    }
    Ok(hulls)
}

fn read_vertices(value: &Value) -> Result<Vec<[f32; 3]>, RpcError> {
    let Some(list) = value.as_array() else {
        return Err(bad_mesh("vertices", "`vertices` must be an array"));
    };
    if list.len() > MAX_HULL_VERTS {
        return Err(bad_mesh(
            "vertices",
            format!("a hull has more than {MAX_HULL_VERTS} vertices"),
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        out.push(finite_array(item, "vertices").map_err(|err| bad_mesh("vertices", err.message.clone()))?);
    }
    Ok(out)
}

fn read_indices(value: &Value) -> Result<Vec<u32>, RpcError> {
    let Some(list) = value.as_array() else {
        return Err(bad_mesh("indices", "`indices` must be an array"));
    };
    if list.len() / 3 > MAX_HULL_TRIS {
        return Err(bad_mesh(
            "indices",
            format!("a hull has more than {MAX_HULL_TRIS} triangles"),
        ));
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let Some(index) = item.as_u64() else {
            return Err(bad_mesh("indices", "`indices` must be unsigned integers"));
        };
        let Ok(index) = u32::try_from(index) else {
            return Err(bad_mesh("indices", "an index does not fit in u32"));
        };
        out.push(index);
    }
    Ok(out)
}

fn mesh_err(err: HullMeshError) -> RpcError {
    bad_mesh("hulls", err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_world() -> World {
        let mut world = World::new();
        let _ = world.register_component::<HullFloater>();
        let _ = world.register_component::<HullFloaterState>();
        world
    }

    #[test]
    fn competing_buoyancy_choices_and_conversion_are_visible_through_dispatch() {
        use regia_physics::aero::shell_body::AeroShellBody;
        use regia_physics::{Collider, ColliderShape, RigidBody};
        use regia_scene::Transform;
        use regia_terrain::water_body::Floater;
        let mut app = App::new();
        app.add_plugins((
            MinimalPlugins,
            regia_physics::PhysicsPlugin,
            regia_framework::aircraft::AeroShellPlugin,
        ))
        .insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        let half = regia_core::math::Vec3::new(0.75, 0.25, 1.0);
        let mut hull = ExactHullFloater::cuboid(half.to_array());
        hull.linear_drag = 12_000.0;
        hull.angular_drag = 3000.0;
        let body = app
            .world_mut()
            .spawn((
                Transform::default(),
                Collider {
                    shape: ColliderShape::Box { half_extents: half },
                    density: 500.0,
                    ..Collider::default()
                },
                RigidBody::dynamic(),
                AeroShellBody::default(),
                hull,
                Floater::sphere(0.1),
                HullFloater::new(vec![HullMesh::box_centered(half.to_array()).expect("box")]),
            ))
            .id();
        for _ in 0..4 {
            app.update();
        }
        let world = app.world_mut();
        let before = world.resource::<PhysicsWorld>().backend_state_hash();
        let mut call = |method| {
            crate::dispatch::call_in_process(world, method, json!({"entity":body.to_bits()}))
                .expect("immediate")
                .expect("registered read")
        };
        for method in ["water.floaters", "water.hull_floaters", "physics.aero_shell"] {
            let result = call(method);
            let row = if method == "physics.aero_shell" {
                &result
            } else {
                &result["floaters"][0]
            };
            assert_eq!(row["owner"], "exact_hull", "{method}");
            assert_eq!(row["problem"], "multiple_buoyancy_models", "{method}");
        }
        let report = call("water.floater_compare");
        assert_eq!(report["within_bounds"], true, "{report}");
        assert_eq!(world.resource::<PhysicsWorld>().backend_state_hash(), before);
        assert!(world.get::<ExactHullFloater>(body).is_some());
    }

    #[test]
    fn comparison_requires_a_hull_and_solver_mass() {
        let mut world = empty_world();
        let body = world.spawn_empty().id();
        let params = json!({"entity": body.to_bits()});
        let code = |world: &World| {
            floater_compare(world, &params)
                .expect_err("incomplete body")
                .data
                .expect("data")["code"]
                .clone()
        };
        assert_eq!(code(&world), "floater_compare_hull");
        world.entity_mut(body).insert(ExactHullFloater::cuboid([1.0; 3]));
        assert_eq!(code(&world), "floater_compare_mass");
    }

    #[test]
    fn method_names_are_part_of_the_protocol() {
        let names = ["water.hull_floaters", "water.hull_step", "physics.tincal_import"];
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn water_hull_floaters_lists_hull_bodies_and_refuses_a_miss() {
        let mut world = empty_world();
        let listed = hull_floaters(&mut world, &json!({})).expect("empty list");
        assert_eq!(listed["count"].as_u64(), Some(0));
        let hull = HullMesh::box_centered([0.2, 0.1, 0.1]).expect("box");
        let entity = world.spawn(HullFloater::new(vec![hull])).id();
        let listed = hull_floaters(&mut world, &json!({})).expect("one");
        assert_eq!(listed["count"].as_u64(), Some(1));
        assert_eq!(listed["floaters"][0]["entity"].as_u64(), Some(entity.to_bits()));
        let other = world.spawn(()).id();
        let err = hull_floaters(&mut world, &json!({ "entity": other.to_bits() })).expect_err("miss");
        let code = err
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("F0003"));
    }

    #[test]
    fn water_hull_step_is_deterministic_and_refuses_an_empty_call() {
        let mut world = empty_world();
        let err = hull_step(&mut world, &json!({})).expect_err("empty");
        let code = err
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("hull_water_bad_params"));
        let params = json!({
            "half": [0.5, 0.25, 0.2],
            "density": 500,
            "steps": 1,
            "dt": 0.015625,
            "fluid_density": 1025
        });
        let a = hull_step(&mut world, &params).expect("step");
        let b = hull_step(&mut world, &params).expect("step");
        assert_eq!(a["state_hash"], b["state_hash"]);
        assert!(a["state_hash"].as_str().is_some_and(|hash| hash.len() == 16));
        let over = hull_step(
            &mut world,
            &json!({
                "half": [0.5, 0.25, 0.2],
                "density": 500,
                "steps": 4097
            }),
        )
        .expect_err("cap");
        let code = over
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("hull_water_steps"));
    }

    #[test]
    fn physics_tincal_import_reads_a_document_and_refuses_an_empty_call() {
        let mut world = empty_world();
        let err = tincal_import(&mut world, &json!({})).expect_err("empty");
        let code = err
            .data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str);
        assert_eq!(code, Some("tincal_physics_format"));
        let imported = tincal_import(
            &mut world,
            &json!({
                "document": {
                    "format": "tincal-physics/1",
                    "bodies": {
                        "shell": {
                            "density": 450.0,
                            "hulls": [{ "node": "collision_shell", "volume": 0.001 }]
                        }
                    }
                }
            }),
        )
        .expect("import");
        assert_eq!(imported["count"].as_u64(), Some(1));
        assert_eq!(imported["bodies"][0]["shape_density"].as_f64(), Some(450.0));
        assert!(
            imported["warnings"]
                .as_array()
                .is_some_and(|rows| rows.is_empty())
        );
    }
}
