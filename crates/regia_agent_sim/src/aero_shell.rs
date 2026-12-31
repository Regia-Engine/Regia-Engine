// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for loads from the outer shape (specs/23 § 3).
//!
//! - `physics.aero_shell` reports one entity's shell: its patches with the force on each, the thin
//!   sections, the hinged parts, the summed force and torque, the center of lift and of mass.
//! - `physics.aero_shell_set` chooses an aircraft's load source and its overrides, or puts shell
//!   loads on any other dynamic body and takes them off.
//!
//! Errors carry the `aero_shell_*` or `aircraft_*` code in `data.code`; see `book/agents/aircraft.md`.

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::shell::{ShellCache, ShellSource};
use regia_physics::aero::shell_body::{
    AeroShapes, AeroShellBody, AeroShellState, LoadSource, ShellModel, ShellReport, ShellShape,
    collider_source,
};
use regia_physics::aero::{AeroError, AircraftController};
use regia_physics::{BodyHandle, PhysicsWorld};
use serde_json::{Value, json};

use crate::aircraft::{aero_error, arr3, entity_opt, no_physics};
use crate::protocol::{INVALID_PARAMS, RpcError};

/// Patches listed when the call does not say how many.
const DEFAULT_PATCHES: usize = 32;
/// The most patches a call can ask for; a shell has at most this many.
const MAX_PATCHES: usize = 256;

fn required_entity(params: &Value) -> Result<Entity, RpcError> {
    entity_opt(params)?.ok_or_else(|| {
        RpcError::invalid_params(
            "`entity` (an aircraft from physics.aircraft, or a dynamic body) is required",
        )
    })
}

fn limit(params: &Value) -> Result<usize, RpcError> {
    match params.get("limit").filter(|v| !v.is_null()) {
        None => Ok(DEFAULT_PATCHES),
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n <= MAX_PATCHES)
            .ok_or_else(|| RpcError::invalid_params(format!("`limit` must be 0..={MAX_PATCHES}"))),
    }
}

fn plugin_missing() -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "aero_shell_plugin_missing",
        "this app does not step shell bodies",
        "add regia_framework::aircraft::AeroShellPlugin (AircraftPlugin includes it)",
    )
}

fn no_shell(entity: Entity) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "aero_shell_none",
        format!("entity {} takes no loads from its shape", entity.to_bits()),
        "physics.aero_shell_set {entity, source: \"shell\"} puts them on a dynamic body",
    )
}

/// One shell as tools see it, whoever owns it.
struct View<'a> {
    source: &'static str,
    shape: Value,
    model: Option<&'a ShellModel>,
    report: Option<ShellReport>,
    hinge_names: Vec<&'a str>,
    /// The body's position and rotation, and the center of mass in body space.
    pose: Option<(Vec3, Quat, Vec3)>,
    overrides: Value,
    steps: u64,
    last_error: Option<&'static str>,
}

fn view_json(entity: Entity, view: &View<'_>, limit: usize) -> Value {
    let world_point = |point: Vec3| {
        view.pose
            .map(|(translation, rotation, _)| arr3(translation + rotation * point))
    };
    let empty = ShellReport::default();
    let report = view.report.as_ref().unwrap_or(&empty);
    let shell = view.model.map(ShellModel::shell);
    let patches = shell.map_or(&[][..], |shell| shell.patches());
    let sections = shell.map_or(&[][..], |shell| shell.sections());
    let force = |index: usize| report.patch_forces.get(index).copied().unwrap_or(Vec3::ZERO);
    let mut order: Vec<usize> = (0..patches.len()).collect();
    order.sort_by(|a, b| {
        force(*b)
            .length_squared()
            .total_cmp(&force(*a).length_squared())
            .then(a.cmp(b))
    });
    let listed: Vec<Value> = order
        .iter()
        .take(limit)
        .map(|&index| {
            let patch = &patches[index];
            let fluid = report.patch_fluid.get(index).copied().unwrap_or_default();
            json!({
                "index": index,
                "center": arr3(patch.center),
                "normal": arr3(patch.normal),
                "area": patch.area,
                "thickness": patch.thickness,
                "condition": patch.condition,
                "section": patch.section,
                "covered": view.model.is_some_and(|model| model.is_covered(index)),
                "force": arr3(force(index)),
                "submerged_share": fluid.submerged_share,
                "density": fluid.density,
                "hydrostatic_force": arr3(fluid.hydrostatic_force),
            })
        })
        .collect();
    let section_rows: Vec<Value> = sections
        .iter()
        .enumerate()
        .map(|(index, section)| {
            let fluid = report.section_fluid.get(index).copied().unwrap_or_default();
            json!({
                "center": arr3(section.center),
                "normal": arr3(section.normal),
                "area": section.area,
                "extents": section.extents,
                "thickness": section.thickness,
                "submerged_share": fluid.submerged_share,
                "density": fluid.density,
                "hydrostatic_force": arr3(fluid.hydrostatic_force),
            })
        })
        .collect();
    let hinges: Vec<Value> = view
        .model
        .map(|model| {
            (0..model.hinge_count())
                .map(|index| {
                    json!({
                        "index": index,
                        "name": view.hinge_names.get(index),
                        "angle_deg": model.hinge_angle(index).map(f32::to_degrees),
                        "patches": model.hinge_patches(index).len(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "entity": entity.to_bits(),
        "source": view.source,
        "shape": view.shape,
        "overrides": view.overrides,
        "area": shell.map_or(0.0, |shell| shell.area()),
        "patch_count": patches.len(),
        "patches": listed,
        "truncated": patches.len() > limit,
        "sections": section_rows,
        "hinges": hinges,
        "force": arr3(report.loads.force),
        "torque": arr3(report.loads.torque),
        "hydrostatic_force": arr3(report.hydrostatic.force),
        "submerged_share": report.submerged_share,
        "center_of_lift": report.center_of_lift.map(arr3),
        "center_of_lift_world": report.center_of_lift.and_then(world_point),
        "center_of_mass": view.pose.map(|(_, _, center)| arr3(center)),
        "center_of_mass_world": view.pose.and_then(|(_, _, center)| world_point(center)),
        "steps": view.steps,
        "last_error": view.last_error,
    })
}

fn report(world: &World, entity: Entity, limit: usize) -> Result<Value, RpcError> {
    let physics = world.get_resource::<PhysicsWorld>().ok_or_else(no_physics)?;
    let with_owner = |view: &View<'_>| {
        let choice = regia_framework::buoyancy::buoyancy_owner(world, entity);
        let mut row = view_json(entity, view, limit);
        row["owner"] = json!(choice.owner);
        row["problem"] = json!(choice.problem);
        row
    };
    if let Some(controller) = world.get::<AircraftController>(entity) {
        let plane = &controller.aircraft;
        let shell = &plane.config().shell;
        let view = View {
            source: shell.source.name(),
            shape: match (shell.source.uses_shell(), plane.shell_source().is_some()) {
                (false, _) => Value::Null,
                (true, true) => json!("mesh"),
                (true, false) if shell.boxes.is_empty() => json!("fuselage"),
                (true, false) => json!("boxes"),
            },
            model: plane.shell(),
            report: plane.shell_report(),
            hinge_names: shell
                .boxes
                .iter()
                .filter(|part| part.hinge.is_some())
                .map(|part| part.name.as_str())
                .collect(),
            pose: physics
                .body_pose(plane.chassis())
                .map(|(at, rotation)| (at, rotation, plane.config().center_of_mass)),
            overrides: json!({
                "parasite_drag_area": shell.parasite_drag_area,
                "reference_area": shell.reference_area,
            }),
            steps: plane.steps(),
            last_error: controller.last_error.as_ref().map(AeroError::code),
        };
        return Ok(with_owner(&view));
    }
    let (Some(config), Some(state)) = (
        world.get::<AeroShellBody>(entity),
        world.get::<AeroShellState>(entity),
    ) else {
        return Err(no_shell(entity));
    };
    let view = View {
        source: if config.enabled { "shell" } else { "off" },
        shape: match &config.shape {
            ShellShape::Colliders => json!("colliders"),
            ShellShape::Named(name) => json!(name),
        },
        model: state.model(),
        report: state.report(),
        hinge_names: Vec::new(),
        pose: world.get::<BodyHandle>(entity).and_then(|body| {
            let (translation, rotation) = physics.body_pose(*body)?;
            Some((
                translation,
                rotation,
                physics.body_mass_info(entity)?.center_of_mass,
            ))
        }),
        overrides: Value::Null,
        steps: state.steps(),
        last_error: state.last_error().map(AeroError::code),
    };
    Ok(with_owner(&view))
}

/// `physics.aero_shell`: one entity's patches, sections, hinged parts, forces and center of lift. The
/// patches come with the largest force ahead; `limit` caps the list.
pub fn aero_shell(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = required_entity(params)?;
    let limit = limit(params)?;
    report(world, entity, limit)
}

/// An override parameter: absent keeps the value, `null` goes back to the default, a number sets it.
fn area_param(params: &Value, field: &str) -> Result<Option<Option<f32>>, RpcError> {
    match params.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => value
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .map(|n| Some(Some(n)))
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a number (m²) or null"))),
    }
}

fn text_param<'a>(params: &'a Value, field: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(field).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{field}` must be a string"))),
    }
}

/// `physics.aero_shell_set`: an aircraft's load source and overrides, or shell loads on another dynamic
/// body. Everything is checked, and the shape scanned, before anything changes.
pub fn aero_shell_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = required_entity(params)?;
    let source = text_param(params, "source")?;
    let shape = text_param(params, "shape")?;
    let drag = area_param(params, "parasite_drag_area")?;
    let reference = area_param(params, "reference_area")?;
    if !world.contains_resource::<PhysicsWorld>() {
        return Err(no_physics());
    }
    if world.get::<AircraftController>(entity).is_some() {
        if shape.is_some() {
            return Err(RpcError::invalid_params(
                "`shape` is for bodies that are not aircraft; an aircraft's shape is `shell.boxes` in its \
                 configuration",
            ));
        }
        let source = source
            .map(|name| {
                LoadSource::from_name(name).ok_or_else(|| {
                    RpcError::invalid_params("`source` of an aircraft must be panels, shell or both")
                })
            })
            .transpose()?;
        world.resource_scope(|world, mut physics: Mut<PhysicsWorld>| {
            let mut controller = world
                .get_mut::<AircraftController>(entity)
                .ok_or_else(|| no_shell(entity))?;
            let mut config = controller.aircraft.config().clone();
            config.shell.source = source.unwrap_or(config.shell.source);
            config.shell.parasite_drag_area = drag.unwrap_or(config.shell.parasite_drag_area);
            config.shell.reference_area = reference.unwrap_or(config.shell.reference_area);
            controller
                .aircraft
                .set_config(&mut physics, config)
                .map_err(|e| aero_error(&e))
        })?;
        return report(world, entity, 0);
    }
    if drag.is_some() || reference.is_some() {
        return Err(RpcError::invalid_params(
            "`parasite_drag_area` and `reference_area` are for aircraft",
        ));
    }
    let body = *world.get::<BodyHandle>(entity).ok_or_else(|| {
        RpcError::not_found(
            format!("entity {} has no physics body", entity.to_bits()),
            "physics.body_info reads one body",
        )
    })?;
    match source {
        Some("off") => {
            let mut target = world.entity_mut(entity);
            if target.take::<AeroShellBody>().is_none() {
                return Err(no_shell(entity));
            }
            Ok(json!({ "entity": entity.to_bits(), "source": "off" }))
        }
        Some("shell") | None => {
            let previous = world.get::<AeroShellBody>(entity).cloned();
            if source.is_none() && previous.is_none() {
                return Err(RpcError::invalid_params("`source` (shell or off) is required"));
            }
            let mut config = previous.unwrap_or_default();
            config.enabled = true;
            match shape {
                None => {}
                Some("colliders") => config.shape = ShellShape::Colliders,
                Some(name) => config.shape = ShellShape::Named(name.to_owned()),
            }
            scan(world, body, &config.shape)?;
            world.entity_mut(entity).insert(config);
            report(world, entity, 0)
        }
        Some(_) => Err(RpcError::invalid_params(
            "`source` of a body that is not an aircraft must be shell or off",
        )),
    }
}

/// Scans `shape` ahead of its use, so a body with an unusable shape is refused by the call.
fn scan(world: &mut World, body: BodyHandle, shape: &ShellShape) -> Result<(), RpcError> {
    let physics = world.get_resource::<PhysicsWorld>().ok_or_else(no_physics)?;
    if !physics.body_is_dynamic(body) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "aero_shell_not_dynamic",
            "the body is not dynamic, so no force moves it",
            "use a dynamic body",
        ));
    }
    let source: ShellSource = match shape {
        ShellShape::Colliders => collider_source(physics, body).map_err(|e| aero_error(&e.into()))?,
        ShellShape::Named(name) => world
            .get_resource::<AeroShapes>()
            .and_then(|shapes| shapes.get(name))
            .cloned()
            .ok_or_else(|| aero_error(&AeroError::UnknownShape { name: name.clone() }))?,
    };
    let mut cache = world
        .get_resource_mut::<ShellCache>()
        .ok_or_else(plugin_missing)?;
    cache.get_or_scan(&source).map_err(|e| aero_error(&e.into()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_physics::aero::asset::AircraftAsset;
    use regia_physics::aero::{spawn_aircraft, trainer};
    use regia_physics::{Collider, ColliderShape, RigidBody, Velocity};
    use regia_scene::Transform;

    fn app(shells: bool) -> App {
        let mut app = App::new();
        app.add_plugins((MinimalPlugins, regia_physics::PhysicsPlugin))
            .insert_resource(TimeUpdateStrategy::ManualDuration(
                std::time::Duration::from_secs_f64(1.0 / 60.0),
            ));
        if shells {
            app.add_plugins(regia_framework::aircraft::AircraftPlugin);
        }
        app.update();
        app
    }

    fn run(app: &mut App, steps: usize) {
        for _ in 0..steps {
            app.update();
        }
    }

    /// A 2 m × 0.1 m × 1 m plate, broadside to its fall.
    fn plate(app: &mut App, body: RigidBody) -> Entity {
        let plate = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, 500.0, 0.0)),
                body,
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(1.0, 0.05, 0.5),
                    },
                    ..Collider::default()
                },
                Velocity::default(),
            ))
            .id();
        run(app, 2);
        plate
    }

    fn code(error: RpcError) -> String {
        error.data.expect("data")["code"]
            .as_str()
            .expect("code")
            .to_owned()
    }

    fn number(value: &Value) -> f64 {
        value.as_f64().unwrap_or_else(|| panic!("a number, not {value}"))
    }

    #[test]
    fn aero_shell_methods_are_in_schema_and_guide() {
        for method in ["physics.aero_shell", "physics.aero_shell_set"] {
            assert!(
                crate::schema::METHODS.iter().any(|schema| schema.name == method),
                "{method} has no schema"
            );
            assert!(
                crate::discovery::guide_mentions(method),
                "{method} has no guide text"
            );
        }
        let topic = crate::discovery::GUIDE_TOPICS
            .iter()
            .any(|topic| topic.name == "aero-shell");
        assert!(topic, "no aero-shell topic");
    }

    #[test]
    fn a_body_gets_loads_from_its_colliders_and_loses_them() {
        let mut app = app(true);
        let plate = plate(&mut app, RigidBody::dynamic());
        let id = json!(plate.to_bits());
        let none = aero_shell(app.world_mut(), &json!({ "entity": id })).expect_err("no shell yet");
        assert_eq!(code(none), "aero_shell_none");
        let set = json!({ "entity": id, "source": "shell" });
        let set = aero_shell_set(app.world_mut(), &set).expect("set");
        assert_eq!(set["source"], "shell");
        assert_eq!(set["shape"], "colliders");
        run(&mut app, 60);
        let row = aero_shell(app.world_mut(), &json!({ "entity": id, "limit": 3 })).expect("read");
        assert_eq!(row["last_error"], Value::Null, "{row}");
        assert_eq!(row["sections"].as_array().map(Vec::len), Some(1), "{row}");
        assert_eq!(row["patches"].as_array().map(Vec::len), Some(3), "{row}");
        assert_eq!(row["truncated"], true);
        assert!(
            number(&row["force"][1]) > 0.0,
            "a falling plate is held up: {row}"
        );
        assert!((number(&row["area"]) - 4.6).abs() < 0.3, "{row}");
        let off = json!({ "entity": id, "source": "off" });
        assert_eq!(
            aero_shell_set(app.world_mut(), &off).expect("off")["source"],
            "off"
        );
        run(&mut app, 2);
        assert_eq!(
            code(aero_shell(app.world_mut(), &json!({ "entity": id })).expect_err("gone")),
            "aero_shell_none"
        );
        assert_eq!(
            code(aero_shell_set(app.world_mut(), &off).expect_err("twice")),
            "aero_shell_none"
        );
    }

    #[test]
    fn an_aircraft_changes_its_load_source() {
        let mut app = app(true);
        let plane = spawn_aircraft(
            app.world_mut(),
            trainer(),
            Vec3::new(0.0, 800.0, 0.0),
            Quat::IDENTITY,
            Vec3::new(0.0, 0.0, -50.0),
        )
        .expect("spawn");
        let id = json!(plane.to_bits());
        run(&mut app, 2);
        let read = json!({ "entity": id });
        let row = aero_shell(app.world_mut(), &read).expect("read");
        assert_eq!(row["source"], "panels");
        assert_eq!(row["patch_count"], 0);
        let both = json!({ "entity": id, "source": "both", "parasite_drag_area": 0.2 });
        aero_shell_set(app.world_mut(), &both).expect("both");
        run(&mut app, 2);
        let row = aero_shell(app.world_mut(), &read).expect("read");
        assert_eq!(row["source"], "both");
        assert_eq!(row["shape"], "fuselage");
        assert!((number(&row["overrides"]["parasite_drag_area"]) - 0.2).abs() < 1.0e-6);
        assert!(number(&row["patch_count"]) > 0.0);
        assert!(number(&row["force"][2]) > 0.0, "the fuselage drags: {row}");
        // The surfaces are the plane's wings, so it cannot fly without them on `shell` and no wing boxes,
        // but the change itself is allowed, and `null` takes the override off.
        let shell = json!({ "entity": id, "source": "shell", "parasite_drag_area": null });
        let row = aero_shell_set(app.world_mut(), &shell).expect("shell");
        assert_eq!(row["overrides"]["parasite_drag_area"], Value::Null);
        let bad = json!({ "entity": id, "parasite_drag_area": -1.0 });
        assert_eq!(
            code(aero_shell_set(app.world_mut(), &bad).expect_err("negative")),
            "aircraft_invalid_config"
        );
        for bad in [
            json!({ "entity": id, "source": "off" }),
            json!({ "entity": id, "shape": "hull" }),
            json!({ "source": "both" }),
        ] {
            assert!(aero_shell_set(app.world_mut(), &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_glider_reports_its_hinge_and_its_center_of_lift() {
        let mut app = app(true);
        let text = include_str!("../../../samples/flight_lab/assets/glider.aircraft.ron");
        let config = AircraftAsset::from_ron(text).expect("asset").into_config();
        let glider = spawn_aircraft(
            app.world_mut(),
            config,
            Vec3::new(0.0, 800.0, 0.0),
            Quat::IDENTITY,
            Vec3::new(0.0, 0.0, -28.0),
        )
        .expect("spawn");
        let id = json!(glider.to_bits());
        let input = json!({ "entity": id, "pitch": 0.5 });
        crate::aircraft::aircraft_input(app.world_mut(), &input).expect("input");
        run(&mut app, 2);
        let row = aero_shell(app.world_mut(), &json!({ "entity": id, "limit": 256 })).expect("read");
        assert_eq!(row["hinges"][0]["name"], "elevator");
        assert!(
            (number(&row["hinges"][0]["angle_deg"]) + 10.0).abs() < 0.01,
            "{}",
            row["hinges"]
        );
        assert!(number(&row["hinges"][0]["patches"]) > 0.0);
        assert_eq!(row["truncated"], false);
        assert!(row["center_of_lift"].is_array(), "{}", row["center_of_lift"]);
        assert!((number(&row["center_of_mass"][2]) + 0.5).abs() < 1.0e-5);
    }

    #[test]
    fn refusals_carry_their_codes_and_change_nothing() {
        let mut with = app(true);
        let fixed = plate(&mut with, RigidBody::static_body());
        let set = json!({ "entity": fixed.to_bits(), "source": "shell" });
        assert_eq!(
            code(aero_shell_set(with.world_mut(), &set).expect_err("static")),
            "aero_shell_not_dynamic"
        );
        let body = plate(&mut with, RigidBody::dynamic());
        let named = json!({ "entity": body.to_bits(), "source": "shell", "shape": "missing" });
        assert_eq!(
            code(aero_shell_set(with.world_mut(), &named).expect_err("no such shape")),
            "aero_shell_unknown_shape"
        );
        assert!(with.world().get::<AeroShellBody>(body).is_none());

        let mut without = app(false);
        let body = plate(&mut without, RigidBody::dynamic());
        let set = json!({ "entity": body.to_bits(), "source": "shell" });
        assert_eq!(
            code(aero_shell_set(without.world_mut(), &set).expect_err("no plugin")),
            "aero_shell_plugin_missing"
        );
        assert!(without.world().get::<AeroShellBody>(body).is_none());
    }

    #[test]
    fn aero_shell_reports_fluid_fields_in_air_and_water() {
        use regia_physics::aero::fluid::{FRESH_WATER_DENSITY, FluidSample, FluidStepInput};
        let mut app = app(true);
        let wing = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, -1.0, 0.0)),
                RigidBody::dynamic(),
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::new(2.0, 0.05, 0.5),
                    },
                    density: 1000.0,
                    ..Collider::default()
                },
                Velocity::default(),
            ))
            .id();
        let id = json!(wing.to_bits());
        run(&mut app, 2);
        aero_shell_set(app.world_mut(), &json!({ "entity": id, "source": "shell" })).expect("set");
        run(&mut app, 2);

        // Air only: submerged_share is 0, density is ISA air (~1.225), hydrostatic_force is zero.
        let air_row = aero_shell(app.world_mut(), &json!({ "entity": id, "limit": 16 })).expect("air");
        assert_eq!(number(&air_row["submerged_share"]), 0.0);
        assert_eq!(number(&air_row["hydrostatic_force"][1]), 0.0);
        let air_sec = &air_row["sections"][0];
        assert_eq!(number(&air_sec["submerged_share"]), 0.0);
        assert!((number(&air_sec["density"]) - 1.225).abs() < 0.05, "{air_sec}");
        assert_eq!(number(&air_sec["hydrostatic_force"][1]), 0.0);

        // Submerged in fresh water at y = 0: submerged_share is 1, density is 1000, hydrostatic_force > 0.
        let patches = air_row["patch_count"].as_u64().expect("patches") as usize;
        let wet = vec![FluidSample::fresh_water(0.0); patches];
        app.world_mut()
            .resource_mut::<FluidStepInput>()
            .set_entity_samples(wing, &wet);
        run(&mut app, 2);
        let water_row = aero_shell(app.world_mut(), &json!({ "entity": id, "limit": 16 })).expect("water");
        assert!(
            (number(&water_row["submerged_share"]) - 1.0).abs() < 1.0e-4,
            "{water_row}"
        );
        assert!(
            number(&water_row["hydrostatic_force"][1]) > 1_000.0,
            "{water_row}"
        );
        let water_sec = &water_row["sections"][0];
        assert!(
            (number(&water_sec["submerged_share"]) - 1.0).abs() < 1.0e-4,
            "{water_sec}"
        );
        assert!(
            (number(&water_sec["density"]) - f64::from(FRESH_WATER_DENSITY)).abs() < 1.0,
            "{water_sec}"
        );
        assert!(
            number(&water_sec["hydrostatic_force"][1]) > 1_000.0,
            "{water_sec}"
        );
    }
}
