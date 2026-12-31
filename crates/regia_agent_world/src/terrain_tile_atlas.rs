// SPDX-License-Identifier: MPL-2.0
//! `terrain.tile_atlas` (ADR-11442, book/agents/terrain-tile-atlas.md): the map's own per-tile
//! surface installed on the terrain pass: grid, slots, layer side, maps, GPU bytes, and with
//! `at: [x, z]` the tile, rectangle, orientation and atlas UV the pass reads at that point.

use regia_app::prelude::*;
use regia_terrain::TerrainTileAtlasHandle;
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn handle(world: &World) -> Result<TerrainTileAtlasHandle, RpcError> {
    let handle = world.get_resource::<TerrainTileAtlasHandle>().cloned().ok_or_else(|| {
        RpcError::not_found(
            "no TerrainTileAtlasHandle resource in this app",
            "insert TerrainSharedDraw::tile_atlas_handle() (or TerrainGpu::tile_atlas_handle()) as a resource",
        )
    })?;
    if !handle.is_linked() {
        return Err(RpcError::not_found(
            "the TerrainTileAtlasHandle resource is not linked to a terrain draw",
            "insert TerrainSharedDraw::tile_atlas_handle() as the resource",
        ));
    }
    Ok(handle)
}

/// `terrain.tile_atlas { at? }`.
#[doc(hidden)]
pub fn tile_atlas(world: &World, params: &Value) -> Result<Value, RpcError> {
    let at = match params.get("at") {
        None | Some(Value::Null) => None,
        Some(Value::Array(xz)) if xz.len() == 2 => {
            let v: Vec<f32> = xz.iter().filter_map(Value::as_f64).map(|v| v as f32).collect();
            match v.as_slice() {
                [x, z] if x.is_finite() && z.is_finite() => Some([*x, *z]),
                _ => return Err(RpcError::wrong_type("at", "[x, z] (finite world metres)")),
            }
        }
        Some(_) => return Err(RpcError::wrong_type("at", "[x, z] (finite world metres)")),
    };
    let handle = handle(world)?;
    let Some(report) = handle.report() else {
        return Ok(json!({ "installed": false, "installs": handle.installs(), "hit": null }));
    };
    let hit = at.and_then(|[x, z]| report.tile_at(x, z));
    let mut out = serde_json::to_value(&report)
        .map_err(|e| RpcError::internal(format!("tile atlas report serialization failed: {e}")))?;
    if let Value::Object(map) = &mut out {
        map.insert("installed".into(), Value::Bool(true));
        map.insert("installs".into(), json!(handle.installs()));
        map.insert(
            "hit".into(),
            serde_json::to_value(hit)
                .map_err(|e| RpcError::internal(format!("tile hit serialization failed: {e}")))?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use regia_terrain::{TileAtlasReport, TileRect};

    use super::*;

    fn report() -> TileAtlasReport {
        TileAtlasReport {
            cols: 2,
            rows: 2,
            samples_per_tile: 16,
            slots: 2,
            side: 64,
            layers: 3,
            normal: false,
            params: true,
            bytes: 1234,
            half_extent: [16.0, 16.0],
            size: [32.0, 32.0],
            sample_max: [32.0, 32.0],
            tiles: vec![
                TileRect {
                    rect: [0.0, 0.0, 0.5, 1.0],
                    orientation: 0,
                },
                TileRect {
                    rect: [0.5, 0.0, 0.5, 1.0],
                    orientation: 2,
                },
                TileRect {
                    rect: [0.0, 0.0, 0.5, 1.0],
                    orientation: 4,
                },
                TileRect {
                    rect: [0.5, 0.0, 0.5, 1.0],
                    orientation: 0,
                },
            ],
        }
    }

    #[test]
    fn reports_the_install_and_the_tile_under_a_point() {
        let mut world = World::new();
        assert!(tile_atlas(&world, &json!({})).is_err(), "no handle: not found");
        world.insert_resource(TerrainTileAtlasHandle::default());
        assert!(
            tile_atlas(&world, &json!({})).is_err(),
            "an unlinked handle: not found"
        );
        let handle = TerrainTileAtlasHandle::linked();
        world.insert_resource(handle.clone());
        let off = tile_atlas(&world, &json!({})).unwrap();
        assert_eq!(off["installed"], false);
        handle.publish(Some(report()));
        let on = tile_atlas(&world, &json!({ "at": [8.0, -8.0] })).unwrap();
        assert_eq!(on["installed"], true);
        assert_eq!(on["cols"], 2);
        assert_eq!(on["params"], true);
        assert_eq!(on["hit"]["col"], 1);
        assert_eq!(on["hit"]["row"], 0);
        assert_eq!(on["hit"]["tile"]["orientation"], 2);
        let outside = tile_atlas(&world, &json!({ "at": [100.0, 0.0] })).unwrap();
        assert_eq!(outside["hit"], Value::Null);
        let err = tile_atlas(&world, &json!({ "at": [1.0] })).unwrap_err();
        assert_eq!(err.code, crate::protocol::INVALID_PARAMS);
    }
}
