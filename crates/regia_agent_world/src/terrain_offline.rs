// SPDX-License-Identifier: MPL-2.0
//! Device-free terrain grid tools and rough-walled tube generation (ADR-12145, ADR-16565).
use crate::protocol::RpcError;
use regia_app::prelude::*;
use regia_terrain::ops::{
    GridFrame,
    tools::{
        FoundationSafety, PadSearch, ResampleFilter, height_diff, rank_pads_safe, resample_with_filter,
        slope_walkability,
    },
    tube::{TubeParams, lava_tube_with_collision},
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PadSearchRequest {
    pub size: [u32; 2],
    pub stride: u32,
    pub limit: usize,
    #[serde(default)]
    pub safety: FoundationSafety,
}

impl PadSearchRequest {
    #[doc(hidden)]
    pub fn into_parts(self) -> (PadSearch, FoundationSafety) {
        (
            PadSearch {
                size: self.size,
                stride: self.stride,
                limit: self.limit,
            },
            self.safety,
        )
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResampleSettings {
    #[serde(default)]
    filter: ResampleFilter,
}

fn field<T: DeserializeOwned>(params: &Value, key: &str) -> Result<T, RpcError> {
    serde_json::from_value(params.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|e| RpcError::invalid_params(format!("{key}: {e}")))
}

/// Run an offline operation on inline samples, without a terrain resource or renderer.
pub fn run(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let operation: String = field(params, "operation")?;
    if operation == "tube" {
        let settings: TubeParams = field(params, "settings")?;
        let built = lava_tube_with_collision(&settings).map_err(|e| crate::terrain_ops::op_error(&e))?;
        return Ok(json!({
            "positions": built.mesh.positions,
            "normals": built.mesh.normals,
            "indices": built.mesh.indices,
            "collision": built.collision,
            "bounds_min": built.bounds_min,
            "bounds_max": built.bounds_max,
        }));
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
            let resample_settings: ResampleSettings = match params.get("settings") {
                Some(v) if !v.is_null() => field(params, "settings")?,
                _ => ResampleSettings::default(),
            };
            let resampled = resample_with_filter(&frame, &heights, &target, resample_settings.filter)
                .map_err(|e| crate::terrain_ops::op_error(&e))?;
            json!({"frame": target, "heights": resampled})
        }
        "slope" | "walkability" => {
            let limit: f32 = match params.get("max_slope_deg") {
                Some(_) => field(params, "max_slope_deg")?,
                None => 30.,
            };
            json!(slope_walkability(&frame, &heights, limit).map_err(|e| crate::terrain_ops::op_error(&e))?)
        }
        "pads" => {
            let req: PadSearchRequest = field(params, "settings")?;
            let (search, safety) = req.into_parts();
            json!({
                "pads": rank_pads_safe(&frame, &heights, &search, &safety)
                    .map_err(|e| crate::terrain_ops::op_error(&e))?
            })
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

    #[test]
    fn kib_procgen_geometry_safety_agent_tube_emits_collision_and_rejects_self_intersection() {
        let mut w = World::new();
        let valid = run(
            &mut w,
            &json!({
                "operation": "tube",
                "settings": {
                    "path": [[0.0, 0.0, 0.0], [0.0, 0.0, 10.0], [0.0, 0.0, 20.0]],
                    "radius_m": 2.0,
                    "sides": 8,
                    "roughness": 0.1,
                    "seed": 7
                }
            }),
        )
        .expect("valid tube");
        assert_eq!(
            valid["collision"]["vertices"]
                .as_array()
                .expect("collision vertices")
                .len(),
            24
        );
        assert_eq!(
            valid["collision"]["indices"]
                .as_array()
                .expect("collision indices")
                .len(),
            32
        );

        let tight_bend = run(
            &mut w,
            &json!({
                "operation": "tube",
                "settings": {
                    "path": [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 1.0]],
                    "radius_m": 2.0,
                    "sides": 8,
                    "roughness": 0.0,
                    "seed": 1
                }
            }),
        );
        assert!(tight_bend.is_err(), "tight bend must be refused over agent RPC");

        // Pad analysis exposes foundation safety and demotes sheer cliff-edge mesas.
        let frame = GridFrame::square(11, 5, 1.0).expect("frame");
        let mut heights = vec![0.0_f32; 11 * 5];
        for r in 1..4_usize {
            for c in 1..4_usize {
                heights[r * 11 + c] = 20.0;
            }
        }
        for r in 0..5_usize {
            for c in 5..11_usize {
                heights[r * 11 + c] = 0.05 * (c - 4) as f32;
            }
        }
        let pads = run(
            &mut w,
            &json!({
                "operation": "pads",
                "frame": frame,
                "heights": heights,
                "settings": {"size": [3, 3], "stride": 1, "limit": 2}
            }),
        )
        .expect("pads");
        assert_eq!(pads["pads"][0]["foundation"]["safe"], json!(true));
        assert!(pads["pads"][0]["rect"][0].as_u64().expect("col") >= 5);
    }

    #[test]
    fn kib_procgen_geometry_safety_agent_resample_and_pad_safety_policies() {
        let mut w = World::new();
        let source = GridFrame::square(9, 9, 1.0).expect("source");
        let target = GridFrame::square(5, 5, 2.0).expect("target");
        let checker: Vec<f32> = (0_usize..81)
            .map(|i| {
                if (i / 9 + i % 9).is_multiple_of(2) {
                    1.0
                } else {
                    -1.0
                }
            })
            .collect();

        // Default resample applies antialiased triangle downsampling.
        let filtered = run(
            &mut w,
            &json!({
                "operation": "resample",
                "frame": source,
                "heights": checker,
                "target": target
            }),
        )
        .expect("default filtered resample");
        let mid = filtered["heights"][2 * 5 + 2].as_f64().expect("mid");
        assert!(
            mid.abs() < 1e-5,
            "default resample must filter Nyquist aliasing, got {mid}"
        );

        // Explicit bilinear and lanczos3 filters work through settings.filter.
        let raw = run(
            &mut w,
            &json!({
                "operation": "resample",
                "frame": source,
                "heights": checker,
                "target": target,
                "settings": {"filter": "bilinear"}
            }),
        )
        .expect("bilinear resample");
        assert_eq!(raw["heights"][2 * 5 + 2].as_f64().expect("raw mid"), 1.0);

        let lanc = run(
            &mut w,
            &json!({
                "operation": "resample",
                "frame": source,
                "heights": checker,
                "target": target,
                "settings": {"filter": "lanczos3"}
            }),
        )
        .expect("lanczos3 resample");
        assert!(lanc["heights"][2 * 5 + 2].as_f64().expect("lanc mid").abs() < 0.05);

        assert!(
            run(
                &mut w,
                &json!({
                    "operation": "resample",
                    "frame": source,
                    "heights": checker,
                    "target": target,
                    "settings": {"filter": "bogus"}
                }),
            )
            .is_err()
        );

        // Loaded terrain.analyze kind pads respects safety.reject_unsafe and require_full_apron.
        let mut world = World::new();
        let mut h = vec![0.0_f32; 65 * 65];
        for r in 2..5_usize {
            for c in 2..5_usize {
                h[r * 65 + c] = 20.0;
            }
        }
        let map = regia_terrain::TerrainMap::from_heights(65, 65, h, 128., 64., -8.).expect("map");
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
        let params = json!({
            "kind": "pads",
            "rect": [1, 1, 6, 6],
            "params": {
                "size": [3, 3],
                "stride": 1,
                "limit": 4,
                "safety": { "reject_unsafe": true }
            }
        });
        let out = match crate::call_local(&mut world, "terrain.analyze", params, Some("pad-safe")) {
            crate::LocalReply::Done(result) => result.expect("analyze pads"),
            crate::LocalReply::Pending(_) => panic!("analysis is synchronous"),
        };
        assert_eq!(out["pads"].as_array().expect("pads").len(), 0);
    }
}
