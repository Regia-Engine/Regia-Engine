// SPDX-License-Identifier: MPL-2.0
//! KI-ED-082: Apply writes the vehicle-tuning fields the panel still skips (trailer, aircraft,
//! bike) and the hover limits and flight the file names. Live Apply and Apply write the same
//! bytes. Counted steps, no clock.

use regia::framework::det_hover::{DetHoverHull, DetHoverId, DetHoverPlugin, DetHoverState};
use regia::physics::aero::{AircraftConfig, AircraftController, spawn_aircraft};
use regia::physics::vehicle_bike::BikeConfig;
use regia::physics::vehicle_trailer::{TrailerConfig, TrailerController, spawn_trailer};
use regia::physics::{PhysicsPlugin, PhysicsWorld};
use regia_app::prelude::{App, MinimalPlugins};
use regia_core::math::{Quat, Vec3};
use regia_detsim::hover::{FlightMode, HoverLimits, HoverParams, hull_handshake_bytes};
use serde_json::{Value, json};

use super::hover::det_hull;
use super::*;

const TRAILER_PATH: &str = "assets/box.trailer.ron";
const AIRCRAFT_PATH: &str = "assets/trainer.aircraft.ron";
const BIKE_PATH: &str = "assets/city.bike.ron";
const HULL_PATH: &str = "assets/racer.hoverhull.ron";

fn project(tag: &str) -> std::path::PathBuf {
    let dir = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(dir.join("assets")).expect("assets dir");
    dir
}

fn world_with_project(dir: &std::path::Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(dir.to_path_buf()),
    });
    world
}

fn call(world: &mut World, name: &str, params: Value) -> Result<Value, RpcError> {
    let list = methods();
    let handler = list
        .iter()
        .find(|(m, _)| m.name == name)
        .map(|(_, h)| *h)
        .unwrap_or_else(|| panic!("{name} is not registered"));
    handler(world, &params)
}

fn set(world: &mut World, asset: &str, field: &str, value: Value) {
    call(
        world,
        "editor.vehicle_tuning_set",
        json!({ "asset": asset, "field": field, "value": value }),
    )
    .unwrap_or_else(|e| panic!("set {asset}.{field}: {e:?}"));
}

fn open_new(world: &mut World, path: &str) {
    call(
        world,
        "editor.vehicle_tuning_open",
        json!({ "path": path, "create": true }),
    )
    .unwrap_or_else(|e| panic!("open {path}: {e:?}"));
}

fn state(world: &mut World) -> Value {
    call(world, "editor.vehicle_tuning_state", Value::Null).expect("state")
}

/// The document's config and the play copy, both through serde, are the same bytes.
fn same_config_bytes<T>(live: &T, doc: &Value, what: &str)
where
    T: serde::Serialize + for<'de> serde::Deserialize<'de> + PartialEq + std::fmt::Debug,
{
    let from_doc: T = serde_json::from_value(doc.clone()).unwrap_or_else(|e| panic!("{what} doc: {e}"));
    let live_bytes = serde_json::to_vec(live).expect("live bytes");
    let doc_bytes = serde_json::to_vec(&from_doc).expect("doc bytes");
    assert_eq!(live_bytes, doc_bytes, "{what}: live Apply and Apply differ");
    assert_eq!(live, &from_doc, "{what}");
}

fn play_world() -> App {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins)
        .add_plugins((regia_scene::ScenePlugin, PhysicsPlugin, DetHoverPlugin));
    app.update();
    let _ = app.world_mut().resource_mut::<PhysicsWorld>();
    app
}

fn playing(world: &mut World) {
    world.insert_resource(crate::pie::PieStatus {
        mode: Some(crate::pie::PlayMode::Playing),
        ..Default::default()
    });
}

/// Acceptance (KI-ED-082): the panel fields Apply used to skip are the bytes a play session
/// steps after Apply. Trailer, aircraft and bike queue the same way a car does; a hover file
/// that names `limits` and `flight` writes those too.
#[test]
fn vehicle_tuning_apply_writes_the_open_fields() {
    let dir = project("vt-apply-open-fields");
    let mut world = world_with_project(&dir);
    let mut play = play_world();

    open_new(&mut world, TRAILER_PATH);
    let trailer = spawn_trailer(
        play.world_mut(),
        TrailerConfig::car_trailer(),
        Vec3::ZERO,
        Quat::IDENTITY,
    )
    .expect("spawn trailer");
    set(&mut world, "trailer", "chassis.chassis_mass", json!(1500.0));
    set(&mut world, "trailer", "coupling.capture_radius", json!(0.5));
    set(&mut world, "trailer", "parking_brake", json!(0.25));
    playing(&mut world);
    let queued = call(
        &mut world,
        "editor.vehicle_tuning_apply",
        json!({ "asset": "trailer", "entity": trailer.to_bits() }),
    )
    .expect("queue trailer");
    assert_eq!(queued["queued"], true);
    assert_eq!(queued["asset"], "trailer");
    {
        let mut panel = world.resource_mut::<VehicleTuning>();
        pump_world(&mut panel, Some(play.world_mut()));
    }
    let live = play
        .world()
        .get::<TrailerController>(trailer)
        .expect("trailer")
        .trailer
        .config()
        .clone();
    let doc = state(&mut world);
    same_config_bytes(&live, &doc["trailer"]["config"], "trailer");
    assert_eq!(live.chassis.chassis_mass, 1500.0_f32);
    assert_eq!(live.coupling.capture_radius, 0.5_f32);
    assert_eq!(live.parking_brake, 0.25_f32);
    assert_ne!(
        live.chassis.chassis_mass,
        TrailerConfig::car_trailer().chassis.chassis_mass
    );

    open_new(&mut world, AIRCRAFT_PATH);
    let aircraft = spawn_aircraft(
        play.world_mut(),
        AircraftConfig::default(),
        Vec3::new(0.0, 2.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn aircraft");
    set(&mut world, "aircraft", "mass", json!(1200.0));
    set(&mut world, "aircraft", "parasite_drag_area", json!(0.8));
    let queued = call(
        &mut world,
        "editor.vehicle_tuning_apply",
        json!({ "asset": "aircraft", "entity": aircraft.to_bits() }),
    )
    .expect("queue aircraft");
    assert_eq!(queued["queued"], true);
    {
        let mut panel = world.resource_mut::<VehicleTuning>();
        pump_world(&mut panel, Some(play.world_mut()));
    }
    let live = play
        .world()
        .get::<AircraftController>(aircraft)
        .expect("aircraft")
        .aircraft
        .config()
        .clone();
    let doc = state(&mut world);
    same_config_bytes(&live, &doc["aircraft"]["config"], "aircraft");
    assert_eq!(live.mass, 1200.0_f32);
    assert_eq!(live.parasite_drag_area, 0.8_f32);

    open_new(&mut world, BIKE_PATH);
    let before = BikeConfig::default();
    set(&mut world, "bike", "wheelbase", json!(1.4));
    set(&mut world, "bike", "gravity", json!(10.0));
    set(&mut world, "bike", "max_lean", json!(0.8));
    set(&mut world, "bike", "max_lean_rate", json!(3.0));
    set(&mut world, "bike", "upright_speed", json!(2.0));
    set(&mut world, "bike", "upright_rate", json!(6.0));
    set(&mut world, "bike", "lean_response", json!(9.0));
    set(&mut world, "bike", "contact_reach", json!(0.9));
    let queued = call(
        &mut world,
        "editor.vehicle_tuning_apply",
        json!({ "asset": "bike" }),
    )
    .expect("queue bike");
    assert_eq!(queued["queued"], true);
    {
        let mut panel = world.resource_mut::<VehicleTuning>();
        pump_world(&mut panel, Some(play.world_mut()));
    }
    let doc = state(&mut world);
    let answer = &doc["bike"]["last_apply"];
    assert_eq!(answer["ok"], true, "{answer}");
    let applied: BikeConfig =
        serde_json::from_value(answer["answer"]["config"].clone()).expect("bike apply config");
    same_config_bytes(&applied, &doc["bike"]["config"], "bike");
    assert_eq!(applied.wheelbase, 1.4_f32);
    assert_eq!(applied.gravity, 10.0_f32);
    assert_eq!(applied.max_lean, 0.8_f32);
    assert_eq!(applied.max_lean_rate, 3.0_f32);
    assert_eq!(applied.upright_speed, 2.0_f32);
    assert_eq!(applied.upright_rate, 6.0_f32);
    assert_eq!(applied.lean_response, 9.0_f32);
    assert_eq!(applied.contact_reach, 0.9_f32);
    assert_ne!(applied.lean_response, before.lean_response);

    open_new(&mut world, HULL_PATH);
    let old = HoverParams::DEFAULT_HULL;
    let hull_entity = play
        .world_mut()
        .spawn((
            DetHoverHull::new(old, HoverLimits::DEFAULT, FlightMode::AirTime),
            DetHoverId(1),
            DetHoverState::at_rest([0.0, 0.0, 0.0], 0.0, &old),
        ))
        .id();
    let before_bytes = hull_handshake_bytes(&old, &HoverLimits::DEFAULT, FlightMode::AirTime);
    set(&mut world, "hoverhull", "limits.hop_apex_m", json!(6.0));
    set(&mut world, "hoverhull", "flight", json!("clamped"));
    let queued = call(
        &mut world,
        "editor.vehicle_tuning_apply",
        json!({ "asset": "hoverhull", "entity": hull_entity.to_bits() }),
    )
    .expect("queue hover");
    assert_eq!(queued["queued"], true);
    {
        let mut panel = world.resource_mut::<VehicleTuning>();
        pump_world(&mut panel, Some(play.world_mut()));
    }
    let hull = *play.world().get::<DetHoverHull>(hull_entity).expect("hull");
    let asset = world
        .resource::<VehicleTuning>()
        .others
        .hoverhull
        .current()
        .expect("open hull")
        .clone();
    let expected = det_hull(&asset);
    let live_bytes = hull_handshake_bytes(&hull.params, &hull.limits, hull.flight);
    let doc_bytes = hull_handshake_bytes(&expected.params, &expected.limits, expected.flight);
    assert_eq!(live_bytes, doc_bytes, "hover live Apply and Apply differ");
    assert_ne!(live_bytes, before_bytes);
    assert_eq!(hull.limits.hop_apex_m, 6.0_f32);
    assert_eq!(hull.flight, FlightMode::Clamped);
    let doc = state(&mut world);
    assert_eq!(doc["hover"]["last_apply"]["answer"]["limits"], "file");
    assert_eq!(doc["hover"]["last_apply"]["answer"]["flight"], "clamped");

    let _ = std::fs::remove_dir_all(&dir);
}
