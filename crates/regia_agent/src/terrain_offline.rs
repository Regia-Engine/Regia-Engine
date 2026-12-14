// SPDX-License-Identifier: MPL-2.0
//! Device-free terrain grid tools and rough-walled tube generation (ADR-12145).
use crate::protocol::RpcError;
use regia_app::prelude::*;
use regia_terrain::ops::{
    GridFrame,
    tools::{PadSearch, height_diff, rank_pads, resample, slope_walkability},
    tube::{TubeParams, lava_tube},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn field<T: DeserializeOwned>(params: &Value, key: &str) -> Result<T, RpcError> {
    serde_json::from_value(params.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| RpcError::invalid_params(format!("{key}: {e}")))
}

/// Run an offline operation on inline samples, without a terrain resource or renderer.
pub fn run(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let operation: String = field(params, "operation")?;
    if operation == "tube" {
        let settings: TubeParams = field(params, "settings")?;
        return Ok(json!(
            lava_tube(&settings).map_err(|e| crate::terrain_ops::op_error(&e))?
        ));
    }
    let frame: GridFrame = field(params, "frame")?;
    let heights: Vec<f32> = field(params, "heights")?;
    let out = match operation.as_str() {
        "diff" => {
            let after: Vec<f32> = field(params, "after")?;
            let tolerance = match params.get("tolerance_m") {
                Some(_) => field(params, "tolerance_m")?,
                None => 0.0,
            };
            json!(
                height_diff(&frame, &heights, &after, tolerance)
                    .map_err(|e| crate::terrain_ops::op_error(&e))?
            )
        }
        "resample" => {
            let target: GridFrame = field(params, "target")?;
            if u64::from(target.cols) * u64::from(target.rows) > 65536 {
                return Err(RpcError::invalid_params(
                    "target is limited to 65536 samples over the protocol",
                ));
            }
            json!({"frame": target, "heights":resample(&frame, &heights, &target).map_err(|e| crate::terrain_ops::op_error(&e))?})
        }
        "slope" | "walkability" => {
            let limit: f32 = match params.get("max_slope_deg") {
                Some(_) => field(params, "max_slope_deg")?,
                None => 30.,
            };
            json!(slope_walkability(&frame, &heights, limit).map_err(|e| crate::terrain_ops::op_error(&e))?)
        }
        "pads" => {
            let settings: PadSearch = field(params, "settings")?;
            json!({"pads":rank_pads(&frame, &heights, &settings).map_err(|e| crate::terrain_ops::op_error(&e))?})
        }
        _ => {
            return Err(RpcError::invalid_params(
                "operation must be diff, resample, pads, slope, walkability or tube",
            ));
        }
    };
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn device_free_tools_validate_and_return_real_results() {
        let mut w = World::new();
        let frame = GridFrame::square(2, 2, 1.).expect("frame");
        let out = run(
            &mut w,
            &json!({"operation":"diff", "frame":frame, "heights":[0,0,0,0], "after":[0,1,0,0]}),
        )
        .expect("diff");
        assert_eq!(out["changed_samples"], 1);
        let out = run(&mut w, &json!({"operation":"pads", "frame":frame, "heights":[0,0,0,0], "settings":{"size":[2,2],"stride":1,"limit":1}})).expect("pads");
        assert_eq!(out["pads"][0]["height_m"], 0.);
        assert!(run(&mut w, &json!({"operation":"resample", "frame":frame, "heights":[0,0,0,0], "target":{"cols":65536,"rows":65536,"cell_m":[1,1],"origin":[0,0]}})).is_err());
    }
}

#[cfg(test)]
mod loaded_pad_tests {
    use super::*;
    #[test]
    fn editor_pad_search_is_discoverable_and_runs_read_only_through_dispatch() {
        let mut world = World::new();
        let map =
            regia_terrain::TerrainMap::from_heights(65, 65, vec![0.; 65 * 65], 128., 64., -8.).expect("map");
        let terrain = regia_terrain::Terrain::new(
            &map.to_heightfield(),
            128.,
            64.,
            -8.,
            regia_terrain::CdlodConfig::default(),
            4,
            regia_terrain::TerrainLayers::default(),
        )
        .expect("terrain");
        world.spawn(terrain);
        world.insert_resource(crate::AgentPermissions {
            config: crate::AgentConfig {
                read_only: true,
                permissions: ["read".to_owned()].into_iter().collect(),
                ..Default::default()
            },
            source: None,
        });
        let schema = crate::schema::method("terrain.analyze").expect("schema");
        assert!(
            schema
                .params
                .iter()
                .any(|p| p.name == "params" && p.kind == "object")
        );
        let params = json!({"kind":"pads","rect":[1,2,5,6],"params":{"size":[2,2],"stride":1,"limit":2}});
        let out = match crate::call_local(&mut world, "terrain.analyze", params, Some("pad-test")) {
            crate::LocalReply::Done(result) => result.expect("read-only search"),
            crate::LocalReply::Pending(_) => panic!("analysis is synchronous"),
        };
        assert_eq!(out["pads"].as_array().expect("pads").len(), 2);
        assert_eq!(out["pads"][0]["rect"], json!([0, 0, 2, 2]));
        assert_eq!(out["pads"][0]["center"], json!([-61., -59.]));
    }
}
