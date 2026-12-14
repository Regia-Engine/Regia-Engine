// SPDX-License-Identifier: MPL-2.0
//! WGS84 local-frame inspection for terrain generation (spec 137).

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    georeference: regia_asset::TerrainGeoreference,
}

fn preview(_: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad = |message| {
        RpcError::new(
            INVALID_PARAMS,
            "terrain_georeference_bad_params",
            message,
            "see book/agents/georeferenced-terrain.md",
        )
    };
    let args: Params = serde_json::from_value(params.clone()).map_err(|e| bad(format!("{e}")))?;
    let [ecef, east, up, south] = args.georeference.local_frame().map_err(bad)?;
    Ok(json!({"ecef_m":ecef,"east":east,"up":up,"south":south,"crs":"EPSG:4979"}))
}

/// Read-only preview of the same anchor used by New terrain.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.terrain_georeference",
            tool: "terrain_georeference",
            description: "Preview the ECEF anchor and local east/up/south frame of a WGS84 terrain grid center.",
            params: &[ParamSchema {
                name: "georeference",
                kind: "object",
                required: true,
                description: "{latitude_deg, longitude_deg, altitude_m}; WGS84 ellipsoidal meters.",
            }],
            result: "{ ecef_m, east, up, south, crs }",
            mutating: false,
            permission: Permission::Read,
        },
        preview as Handler,
    )]
}
