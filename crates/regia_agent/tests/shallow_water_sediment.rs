// SPDX-License-Identifier: MPL-2.0
//! A local client inspects and consumes a live shallow-water layer through the protocol.

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::{App, Render, World};
use regia_render::RenderDevice;
use regia_terrain::shallow_water::{ShallowDisc, ShallowDiscs, ShallowWaterPlugin};
use regia_terrain::{MinMaxPyramid, Terrain, TerrainEdits, TerrainMap, TerrainStrokeLog, WaterClock};
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(reply) => reply,
        LocalReply::Pending(_) => panic!("{method} must answer synchronously"),
    }
}

#[test]
fn gpu_sediment_protocol_bakes_the_inspected_layer_once() {
    let mut app = App::new();
    app.add_plugins(ShallowWaterPlugin)
        .insert_resource(RenderDevice::shared_headless().expect("headless device"))
        .init_resource::<WaterClock>()
        .insert_resource(ShallowDiscs(vec![ShallowDisc {
            center: [0.25, 0.25],
            bottom: 0.0,
            radius: 2.0,
            velocity: [1.0, 0.0],
        }]));
    let world = app.world_mut();
    let settings = json!({
        "enabled": true, "size": 32, "cell_size": 0.5, "rest_level": 0.8,
        "coupling": {"bodies": true, "own_shore": true},
        "sediment": {"enabled": true, "material": "sand"}
    });
    call(world, "water.shallow_set", settings).expect("enable");
    world.run_schedule(Render);
    let bake = |world: &mut World| call(world, "water.shallow_sediment_bake", json!({"cap_m": 0.00001}));
    let error = bake(world).expect_err("no authored terrain");
    assert_eq!(error.data.expect("details")["code"], "water_shallow_no_terrain");

    let map = TerrainMap::from_heights(65, 65, vec![0.0; 65 * 65], 32.0, 10.0, -5.0).expect("map");
    let minmax = MinMaxPyramid::build(&map, 2).expect("pyramid");
    let terrain = world
        .spawn(Terrain {
            map,
            minmax,
            root_level: 2,
            cdlod: Default::default(),
            layers: Default::default(),
            holes: None,
            water: None,
        })
        .id();
    world.resource_mut::<WaterClock>().tick += 2;
    world.run_schedule(Render);
    let inspect = |world: &mut World| {
        call(world, "water.shallow_state", json!({"point":[0.25, 0.25]})).expect("readback")
    };
    let state = inspect(world);
    assert!(state["point"]["optical_load"].as_f64().is_some_and(|v| v > 0.0));
    assert!(state["point"]["offset_m"].as_f64().is_some_and(|v| v < 0.0));
    assert!(state["sediment"]["suspended"].as_f64().is_some_and(|v| v > 0.0));
    // The blocking copy completed after the background copy at the same tick.
    world.run_schedule(Render);
    let cached = call(world, "water.shallow_state", json!({})).expect("cached balance");
    assert_eq!(cached["sediment"], state["sediment"]);

    let done = bake(world).expect("bake");
    assert_eq!(done["entity"], terrain.to_bits());
    assert_eq!(done["undoable"], true);
    assert!(done["changed"].as_u64().is_some_and(|n| n > 0));
    assert_eq!(inspect(world)["sediment"]["suspended"], 0.0);
    assert_eq!(bake(world).expect("consumed")["changed"], 0);
    assert_eq!(world.get::<TerrainEdits>(terrain).expect("edits").generation(), 1);
    assert_eq!(world.resource::<TerrainStrokeLog>().strokes.len(), 1);
}
