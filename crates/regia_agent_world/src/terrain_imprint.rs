// SPDX-License-Identifier: MPL-2.0
//! Terrain body imprints on the agent protocol (ADR-16982, `book/agents/terrain-sand.md`):
//! - `terrain.imprint_config`: turn imprints on or off and set the response of each terrain
//!   material (firmness, share to the rim, maximum depth), the sink rate, the rim width and the
//!   slump budget of the imprint windows.
//! - `terrain.imprint_state`: read the settings, the awake windows, the volume moved so far, the
//!   operation totals and the contacts that made no operation, with the reason.

use regia_app::prelude::*;
use regia_framework::terrain_imprint::TerrainImprintFeed;
use regia_terrain::{
    DirtyRect, ImprintConfigError, ImprintMaterial, ImprintRuntime, ImprintSettings, ImprintSkipReason,
    SandMaterial,
};
use serde_json::{Map, Value, json};

use crate::params::{check_known_and_types, opt_bool, opt_f64, opt_object, opt_str, opt_u64};
use crate::protocol::{self, RpcError};
use crate::terrain_runtime::first_terrain;

const HINT: &str = "see book/agents/terrain-sand.md";

/// Most awake windows `terrain.imprint_state` lists; `active_windows` still counts all of them.
const MAX_WINDOWS_LISTED: usize = 64;

fn config_err(err: &ImprintConfigError) -> RpcError {
    let mut rpc = RpcError::new(protocol::INVALID_PARAMS, err.code(), err.to_string(), HINT);
    if let Some(Value::Object(data)) = rpc.data.as_mut() {
        data.insert("param".into(), Value::String(err.field.clone()));
        data.insert("range".into(), Value::String(err.range.into()));
    }
    rpc
}

fn material_names() -> String {
    SandMaterial::ALL.map(SandMaterial::id).join(", ")
}

fn parse_material(name: &str) -> Result<SandMaterial, RpcError> {
    SandMaterial::from_id(name).ok_or_else(|| {
        RpcError::invalid_params(format!(
            "unknown terrain material `{name}` (expected one of {})",
            material_names()
        ))
    })
}

fn apply_material(
    name: &str,
    entry: &Value,
    base: ImprintMaterial,
    preset: ImprintMaterial,
) -> Result<ImprintMaterial, RpcError> {
    if entry.is_null() {
        return Ok(preset);
    }
    let Some(fields) = entry.as_object() else {
        return Err(RpcError::invalid_params(format!(
            "`materials.{name}` must be an object or null"
        )));
    };
    let mut response = base;
    for (key, value) in fields {
        let Some(number) = value.as_f64() else {
            return Err(RpcError::invalid_params(format!(
                "`materials.{name}.{key}` must be a number"
            )));
        };
        let number = number as f32;
        match key.as_str() {
            "firmness_pa" => response.firmness_pa = number,
            "rim_share" => response.rim_share = number,
            "max_depth_m" => response.max_depth_m = number,
            other => {
                return Err(RpcError::invalid_params(format!(
                    "`materials.{name}` has no field `{other}` (expected firmness_pa, rim_share, or \
                     max_depth_m)"
                )));
            }
        }
    }
    Ok(response)
}

fn apply_overrides(settings: &mut ImprintSettings, params: &Value) -> Result<(), RpcError> {
    if let Some(enabled) = opt_bool(params, "enabled")? {
        settings.enabled = enabled;
    }
    if let Some(name) = opt_str(params, "default_material")? {
        settings.default_material = parse_material(name)?;
    }
    if let Some(rate) = opt_f64(params, "sink_rate_m_per_s")? {
        settings.sink_rate_m_per_s = rate as f32;
    }
    if let Some(width) = opt_f64(params, "rim_width_m")? {
        settings.rim_width_m = width as f32;
    }
    if let Some(speed) = opt_f64(params, "slip_full_speed_m_per_s")? {
        settings.slip_full_speed_m_per_s = speed as f32;
    }
    if let Some(passes) = opt_u64(params, "relax_iterations_per_step")? {
        settings.relax_iterations_per_step = u32::try_from(passes).unwrap_or(u32::MAX);
    }
    if let Some(cells) = opt_u64(params, "relax_max_cells_per_step")? {
        settings.relax_max_cells_per_step = u32::try_from(cells).unwrap_or(u32::MAX);
    }
    if let Some(steps) = opt_u64(params, "publish_awake_steps")? {
        settings.publish_awake_steps = u32::try_from(steps).unwrap_or(u32::MAX);
    }
    if let Some(materials) = opt_object(params, "materials")? {
        for (name, entry) in materials {
            let material = parse_material(name)?;
            let response = apply_material(
                name,
                entry,
                settings.material(material),
                ImprintMaterial::preset(material),
            )?;
            settings.set_material(material, response);
        }
    }
    Ok(())
}

fn settings_json(settings: &ImprintSettings) -> Map<String, Value> {
    let mut materials = Map::new();
    for material in SandMaterial::ALL {
        let response = settings.material(material);
        materials.insert(
            material.id().to_owned(),
            json!({
                "firmness_pa": response.firmness_pa,
                "rim_share": response.rim_share,
                "max_depth_m": response.max_depth_m,
            }),
        );
    }
    let mut body = Map::new();
    body.insert("enabled".into(), json!(settings.enabled));
    body.insert("default_material".into(), json!(settings.default_material.id()));
    body.insert("sink_rate_m_per_s".into(), json!(settings.sink_rate_m_per_s));
    body.insert("rim_width_m".into(), json!(settings.rim_width_m));
    body.insert(
        "slip_full_speed_m_per_s".into(),
        json!(settings.slip_full_speed_m_per_s),
    );
    body.insert(
        "relax_iterations_per_step".into(),
        json!(settings.relax_iterations_per_step),
    );
    body.insert(
        "relax_max_cells_per_step".into(),
        json!(settings.relax_max_cells_per_step),
    );
    body.insert("publish_awake_steps".into(), json!(settings.publish_awake_steps));
    body.insert("materials".into(), Value::Object(materials));
    body
}

fn rect_json(rect: DirtyRect) -> Value {
    json!({
        "col_start": rect.col_start,
        "col_end": rect.col_end,
        "row_start": rect.row_start,
        "row_end": rect.row_end,
    })
}

/// `terrain.imprint_config`: set body imprint settings. Omitted fields keep their values.
pub fn imprint_config(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.imprint_config", params, &[])?;
    let mut settings = world
        .get_resource::<ImprintSettings>()
        .copied()
        .unwrap_or_default();
    apply_overrides(&mut settings, params)?;
    settings.validate().map_err(|err| config_err(&err))?;
    world.insert_resource(settings);
    Ok(Value::Object(settings_json(&settings)))
}

/// `terrain.imprint_state`: read imprint settings, awake windows, moved volume, operation totals
/// and skipped contacts.
pub fn imprint_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.imprint_state", params, &[])?;
    let has_terrain = first_terrain(world).is_some();
    let settings = world
        .get_resource::<ImprintSettings>()
        .copied()
        .unwrap_or_default();
    let mut body = settings_json(&settings);
    body.insert("has_terrain".into(), json!(has_terrain));

    let idle = ImprintRuntime::default();
    let runtime = world.get_resource::<ImprintRuntime>().unwrap_or(&idle);
    let windows: Vec<Value> = runtime
        .windows()
        .iter()
        .take(MAX_WINDOWS_LISTED)
        .map(|window| {
            json!({
                "rect": rect_json(window.rect),
                "passes_left": window.passes_left,
                "awake_steps": window.awake_steps,
                "unpublished": window.unpublished.map(rect_json),
            })
        })
        .collect();
    let mut skipped = Map::new();
    for (reason, count) in ImprintSkipReason::ALL.iter().zip(runtime.skip_counts()) {
        skipped.insert(reason.as_str().to_owned(), json!(count));
    }
    let last_skipped: Vec<Value> = runtime
        .last_skips()
        .iter()
        .map(|skip| json!({ "body": skip.body, "reason": skip.reason.as_str() }))
        .collect();
    body.insert("sleeping".into(), json!(runtime.is_sleeping()));
    body.insert("active_windows".into(), json!(runtime.windows().len()));
    body.insert("windows".into(), Value::Array(windows));
    body.insert("tracked_bodies".into(), json!(runtime.tracked_bodies()));
    body.insert("pressed_samples".into(), json!(runtime.pressed_samples()));
    body.insert("imprint_ops".into(), json!(runtime.ops_total()));
    body.insert("slump_ops".into(), json!(runtime.slump_ops_total()));
    body.insert("windows_settled".into(), json!(runtime.windows_settled_total()));
    body.insert("publishes".into(), json!(runtime.publishes_total()));
    body.insert("moved_volume_m3".into(), json!(runtime.moved_volume_m3()));
    body.insert(
        "moved_volume_mm3".into(),
        json!(runtime.moved_volume_mm3().to_string()),
    );
    body.insert("last_step_cells".into(), json!(runtime.last_step_cells()));
    body.insert("skipped".into(), Value::Object(skipped));
    body.insert("last_skipped".into(), Value::Array(last_skipped));

    let feed = world
        .get_resource::<TerrainImprintFeed>()
        .map(|feed| (feed.stats(), feed.bodies_in_contact()));
    body.insert(
        "feed".into(),
        match feed {
            Some((stats, bodies)) => json!({
                "bodies_in_contact": bodies,
                "fed": stats.fed,
                "held": stats.held,
                "no_outline": stats.no_outline,
            }),
            None => Value::Null,
        },
    );
    Ok(Value::Object(body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalReply, call_local};
    use regia_terrain::{
        CdlodConfig, DeformOpMm, ImprintContact, Terrain, TerrainDeformation, TerrainLayers,
    };

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        match call_local(world, method, params, None) {
            LocalReply::Done(result) => result,
            LocalReply::Pending(_) => panic!("{method} unexpectedly deferred"),
        }
    }

    fn regia_code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn spawn_terrain(world: &mut World) -> Entity {
        let side = 65u32;
        let hf = regia_asset::Heightfield {
            width: side,
            height: side,
            samples: vec![32768; (side * side) as usize],
        };
        let terrain = Terrain::new(
            &hf,
            16.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            5,
            TerrainLayers::default(),
        )
        .expect("terrain");
        world.spawn(terrain).id()
    }

    #[test]
    fn imprint_config_sets_values_and_refuses_out_of_range() {
        let mut world = World::new();
        world.init_resource::<Time>();
        let state = call(&mut world, "terrain.imprint_state", json!({})).expect("state");
        assert_eq!(state["enabled"], false);
        assert_eq!(state["has_terrain"], false);
        assert_eq!(state["sleeping"], true);
        assert_eq!(state["active_windows"], 0);
        assert_eq!(state["imprint_ops"], 0);
        assert_eq!(state["moved_volume_mm3"], "0");
        assert_eq!(state["skipped"]["light_load"], 0);
        assert!(state["feed"].is_null());

        let configured = call(
            &mut world,
            "terrain.imprint_config",
            json!({
                "enabled": true,
                "default_material": "soil",
                "rim_width_m": 0.75,
                "materials": { "sand": { "firmness_pa": 2000.0, "max_depth_m": 0.2 } }
            }),
        )
        .expect("config");
        assert_eq!(configured["enabled"], true);
        assert_eq!(configured["default_material"], "soil");
        assert_eq!(configured["rim_width_m"], 0.75);
        assert_eq!(configured["materials"]["sand"]["firmness_pa"], 2000.0);
        let stored = *world.resource::<ImprintSettings>();
        assert!(stored.enabled);
        assert_eq!(stored.material(SandMaterial::Sand).max_depth_m, 0.2);
        assert_eq!(
            stored.material(SandMaterial::Sand).rim_share,
            ImprintMaterial::preset(SandMaterial::Sand).rim_share
        );

        let bad = call(
            &mut world,
            "terrain.imprint_config",
            json!({ "materials": { "sand": { "rim_share": 1.5 } } }),
        )
        .expect_err("rim share above one");
        assert_eq!(regia_code(&bad), "imprint_config_out_of_range");
        assert_eq!(
            bad.data.as_ref().and_then(|data| data.get("param")),
            Some(&json!("materials.sand.rim_share"))
        );
        crate::contract::assert_listed("terrain.imprint_config", "imprint_config_out_of_range");
        let direct = imprint_config(&mut world, &json!({ "sink_rate_m_per_s": 0.0 })).expect_err("rate");
        assert_eq!(regia_code(&direct), "imprint_config_out_of_range");
        let gated = call(
            &mut world,
            "terrain.imprint_config",
            json!({ "sink_rate_m_per_s": 0.0 }),
        )
        .expect_err("published range");
        assert_eq!(regia_code(&gated), "F0002");
        let unknown = call(
            &mut world,
            "terrain.imprint_config",
            json!({ "materials": { "mud": {} } }),
        )
        .expect_err("unknown material");
        assert_eq!(unknown.code, protocol::INVALID_PARAMS);
        // A refused call changes nothing.
        assert_eq!(*world.resource::<ImprintSettings>(), stored);

        let reset = call(
            &mut world,
            "terrain.imprint_config",
            json!({ "materials": { "sand": null } }),
        )
        .expect("preset");
        assert_eq!(
            reset["materials"]["sand"]["max_depth_m"],
            json!(ImprintMaterial::preset(SandMaterial::Sand).max_depth_m)
        );
    }

    #[test]
    fn imprint_state_reports_volume_skips_and_deform_state_counts_ops() {
        let mut world = World::new();
        world.init_resource::<Time>();
        let entity = spawn_terrain(&mut world);
        call(&mut world, "terrain.imprint_config", json!({ "enabled": true })).expect("config");
        world.insert_resource(TerrainDeformation::new());
        world.insert_resource(ImprintRuntime::default());

        let settings = *world.resource::<ImprintSettings>();
        let crate_contact = ImprintContact::pressed_box(7, [0.0, 0.0], [0.5, 0.5], 500.0 * 9.81);
        let ball = ImprintContact::pressed_disc(9, [4.0, 4.0], 0.5, 1.0);
        for _ in 0..30 {
            world.resource_scope(|world, mut deform: Mut<TerrainDeformation>| {
                world.resource_scope(|world, mut runtime: Mut<ImprintRuntime>| {
                    let mut terrain = world.get_mut::<Terrain>(entity).expect("terrain");
                    runtime.step(
                        &settings,
                        &mut deform,
                        &mut terrain.map,
                        None,
                        &[crate_contact, ball],
                        16_667,
                    );
                });
            });
        }

        let state = call(&mut world, "terrain.imprint_state", json!({})).expect("state");
        assert_eq!(state["has_terrain"], true);
        assert!(state["imprint_ops"].as_u64().expect("ops") > 0);
        assert!(state["moved_volume_m3"].as_f64().expect("volume") > 0.0);
        assert_ne!(state["moved_volume_mm3"], "0");
        assert_eq!(state["tracked_bodies"], 1);
        assert!(state["skipped"]["light_load"].as_u64().expect("skips") >= 30);
        let last = state["last_skipped"].as_array().expect("last skipped");
        assert!(
            last.iter()
                .any(|skip| skip["body"] == 9 && skip["reason"] == "light_load")
        );

        let deform_state = call(&mut world, "terrain.deform_state", json!({})).expect("deform state");
        let listed = deform_state["imprint_ops"].as_u64().expect("imprint ops");
        let in_journal = world
            .resource::<TerrainDeformation>()
            .journal()
            .iter()
            .flat_map(|entry| entry.ops.iter())
            .filter(|op| matches!(op, DeformOpMm::Imprint { .. }))
            .count() as u64;
        assert!(listed > 0);
        assert_eq!(listed, in_journal);
        let recent = deform_state["recent_imprints"]
            .as_array()
            .expect("recent imprints");
        assert!(!recent.is_empty());
        assert_eq!(recent[0]["footprint"], "box");
        assert_eq!(recent[0]["half_extents_m"], json!([0.5, 0.5]));
    }
}
