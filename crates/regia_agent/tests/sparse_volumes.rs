// SPDX-License-Identifier: MPL-2.0
//! Baked liquid to sparse density, through the production agent handlers (ADR-11222).
use regia_app::prelude::*;
use serde_json::json;

#[test]
fn sparse_volume_from_fluid_bake() -> Result<(), String> {
    let mut world = World::new();
    world.init_resource::<regia_app::Time>();
    let created = regia_agent::fluid::create(&mut world, &json!({"preset":"dam_break","particle_cap":1000}))
        .map_err(|e| format!("{e:?}"))?;
    let id = created["id"].as_u64().ok_or("no fluid id")?;
    regia_agent::fluid::step(&mut world, &json!({"id":id,"steps":1})).map_err(|e| format!("{e:?}"))?;
    regia_agent::fluid::bake(&mut world, &json!({"id":id,"steps":1})).map_err(|e| format!("{e:?}"))?;
    let expected_particles = {
        let fluids = world
            .get_resource::<regia_fluid::FluidWorld>()
            .ok_or("no fluid world")?;
        let fluid_id = u32::try_from(id).map_err(|error| error.to_string())?;
        let entry = fluids.get(fluid_id).ok_or("no baked simulation")?;
        let baked = entry
            .cache
            .as_ref()
            .ok_or("no fluid cache")?
            .play(0)
            .map_err(|error| error.to_string())?;
        baked
            .kinds
            .iter()
            .filter(|&&kind| kind == regia_fluid::PointKind::Liquid as u8)
            .count()
    };
    let result = rpc(
        &mut world,
        "scene.volume_from_fluid",
        json!({"fluid_entity":id,"frame":0}),
    )?;
    let mass = result["total_density"].as_f64().ok_or("no total_density")?;
    assert_eq!(
        result["liquid_particles"].as_u64(),
        Some(expected_particles as u64)
    );
    let expected = expected_particles as f64 / 8.0;
    eprintln!("baked liquid_particles={expected_particles} density={mass} expected={expected}");
    assert!(expected > 0.0);
    assert!((mass / expected - 1.0).abs() <= 0.001, "{mass} != {expected}");
    let stats = rpc(&mut world, "render.volumes", json!({}))?;
    assert_eq!(stats["count"], 1);
    let before = rpc(
        &mut world,
        "render.set_volume_quality",
        json!({"steps":256,"shadow_res":8}),
    )?;
    assert_eq!(before["steps"], 256);
    assert_eq!(before["shadow_res"], 8);
    let bad = rpc(
        &mut world,
        "render.set_volume_quality",
        json!({"steps":128,"shadow_res":0}),
    );
    assert!(bad.is_err());
    assert_eq!(rpc(&mut world, "render.volumes", json!({}))?, before);
    Ok(())
}

fn rpc(world: &mut World, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    match regia_agent::call_local(world, method, params, None) {
        regia_agent::LocalReply::Done(result) => result.map_err(|e| format!("{e:?}")),
        regia_agent::LocalReply::Pending(_) => Err("sparse volume method unexpectedly deferred".into()),
    }
}

#[test]
fn volume_mutations_require_scene_permission() -> Result<(), String> {
    let mut world = World::new();
    world.init_resource::<regia_app::Time>();
    let mut permissions = regia_agent::AgentPermissions::default();
    permissions.config.read_only = true;
    world.insert_resource(permissions);
    let before = rpc(&mut world, "render.volumes", json!({}))?;
    for (method, params) in [
        ("render.set_volume_quality", json!({"steps":128})),
        ("scene.volume_from_fluid", json!({"fluid_entity":1,"frame":0})),
    ] {
        match regia_agent::call_local(&mut world, method, params, None) {
            regia_agent::LocalReply::Done(Err(error)) => assert_eq!(
                error
                    .data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(|v| v.as_str()),
                Some("F0012")
            ),
            reply => return Err(format!("mutation was not denied: {reply:?}")),
        }
    }
    assert_eq!(rpc(&mut world, "render.volumes", json!({}))?, before);
    Ok(())
}
