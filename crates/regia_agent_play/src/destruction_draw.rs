// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface of the destruction chunk draw path (`regia_framework::destruction_draw`,
//! book `agents/destruction-draw.md`): `physics.destruction_draw` reports what the draw path holds
//! and sets its options.
//!
//! Without `DestructionDrawPlugin` the method answers `NOT_FOUND` (`F0003`) naming the plugin.

use regia_app::prelude::*;
use regia_framework::destruction_draw::{
    BoxCutCache, BoxCutStats, BreakHeat, DestructionDrawSettings, DestructionDrawStats, DestructionMeshes,
    HostChunk, HostChunkDraw, HostChunkHeat,
};
use regia_framework::destruction_fx::HostChunkSocket;
use regia_physics::destruction::Destruction;
use regia_render::{MeshRenderer, RenderOverride};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn not_installed() -> RpcError {
    RpcError::not_found(
        "no DestructionDrawSettings resource in this app",
        "add regia_framework::destruction_draw::DestructionDrawPlugin to draw chunks",
    )
}

/// Checks the whole row before any requested settings are applied.
fn heat_row(value: &Value) -> Result<(&str, BreakHeat), RpcError> {
    let asset = crate::params::opt_str(value, "asset")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("heat.asset must name a mesh set"))?;
    let row: BreakHeat = serde_json::from_value(value.clone())
        .map_err(|e| RpcError::invalid_params(format!("invalid heat row: {e}")))?;
    if !row.heat_seconds.is_finite()
        || row.heat_seconds < 0.0
        || !row.heat_emissive.iter().all(|c| (0.0..=1.0).contains(c))
    {
        return Err(RpcError::invalid_params(
            "heat_seconds must be finite and nonnegative, heat_emissive must be RGB in 0..=1",
        ));
    }
    Ok((asset, row))
}

/// `physics.destruction_draw { debris_lod?, hide_intact? }`: the draw path's settings and counters,
/// and the asset names with a mesh set (`book/agents/destruction-draw.md`).
#[doc(hidden)]
pub fn destruction_draw(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<DestructionDrawStats>()
        || !world.contains_resource::<DestructionDrawSettings>()
    {
        return Err(not_installed());
    }
    // Every parameter is checked before any applies: a refused call changes nothing.
    let debris_lod = match params.get("debris_lod") {
        None => None,
        Some(v) => Some(
            v.as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid_params("`debris_lod` must be an integer 0 to 255"))?,
        ),
    };
    let hide_intact = match params.get("hide_intact") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| RpcError::invalid_params("`hide_intact` must be true or false"))?,
        ),
    };
    let heat = params.get("heat").map(heat_row).transpose()?;
    if let Some((asset, row)) = heat {
        let Some(mut table) = world.get_resource_mut::<HostChunkHeat>() else {
            return Err(not_installed());
        };
        table.0.insert(asset.to_owned(), row);
    }
    let settings = {
        let Some(mut settings) = world.get_resource_mut::<DestructionDrawSettings>() else {
            return Err(not_installed());
        };
        if let Some(v) = debris_lod {
            settings.debris_lod = v;
        }
        if let Some(v) = hide_intact {
            settings.hide_intact = v;
        }
        *settings
    };
    let changed = debris_lod.is_some() || hide_intact.is_some() || heat.is_some();
    let host_chunks = world.query::<&HostChunk>().iter(world).count();
    let host_sockets = world.query::<&HostChunkSocket>().iter(world).count();
    let mut host_surface_draws = 0;
    let mut host_cut_draws = 0;
    let mut hot_cuts = 0;
    for (part, mr, over) in world
        .query::<(&HostChunkDraw, &MeshRenderer, Option<&RenderOverride>)>()
        .iter(world)
    {
        if part.cut {
            host_cut_draws += 1;
            let mat_glow = mr.material.emissive != [0.0; 3] && mr.material.emissive_intensity > 0.0;
            hot_cuts += usize::from(over.is_some_and(|o| o.emissive.is_some()) || mat_glow);
        } else {
            host_surface_draws += 1;
        }
    }
    let mesh_sets: Vec<&str> = world
        .get_resource::<DestructionMeshes>()
        .map(|m| m.names().collect())
        .unwrap_or_default();
    let Some(stats) = world.get_resource::<DestructionDrawStats>() else {
        return Err(not_installed());
    };
    Ok(json!({
        "changed": changed,
        "destruction": world.contains_resource::<Destruction>(),
        "settings": {
            "debris_lod": settings.debris_lod,
            "hide_intact": settings.hide_intact,
        },
        "mesh_sets": mesh_sets,
        "heat": world.get_resource::<HostChunkHeat>().map(|h| &h.0),
        "host": {
            "chunks": host_chunks, "surface_draws": host_surface_draws,
            "cut_draws": host_cut_draws, "hot_cuts": hot_cuts, "sockets": host_sockets,
        },
        "stats": {
            "instances_drawn": stats.instances_drawn,
            "attached_draws": stats.attached_draws,
            "debris_draws": stats.debris_draws,
            "intact_hidden": stats.intact_hidden,
            "missing_sets": stats.missing_sets,
            "mismatched_sets": stats.mismatched_sets,
            "missing": stats.missing,
        },
    }))
}

fn box_cut_stats_json(stats: BoxCutStats, idle_seconds: f32, upload_budget_tris: u64) -> Value {
    json!({
        "sets_cached": stats.sets_cached,
        "pending": stats.pending,
        "triangles": stats.triangles,
        "last_cut_ms": stats.last_cut_ms,
        "pinned_keys": stats.pinned_keys,
        "pending_upload_parts": stats.pending_upload_parts,
        "idle_seconds": idle_seconds,
        "upload_budget_tris": upload_budget_tris,
    })
}

/// Predicate snapshot of [`BoxCutCache`] for `play.wait_until` and `play.expect`.
#[doc(hidden)]
pub fn box_cut_snapshot(world: &World) -> Value {
    match world.get_resource::<BoxCutCache>() {
        Some(cache) => box_cut_stats_json(cache.stats(), cache.idle_seconds, cache.upload_budget_tris),
        None => box_cut_stats_json(BoxCutStats::default(), 0.0, 0),
    }
}

/// `destruction.box_cut_stats {}`: runtime box-cut cache counters (`book/agents/destruction-box-cut.md`).
#[doc(hidden)]
pub fn box_cut_stats(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let Some(cache) = world.get_resource::<BoxCutCache>() else {
        return Err(RpcError::not_found(
            "no BoxCutCache resource in this app",
            "add regia_framework::destruction_draw::DestructionDrawPlugin or insert BoxCutCache",
        ));
    };
    Ok(box_cut_stats_json(
        cache.stats(),
        cache.idle_seconds,
        cache.upload_budget_tris,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use regia_framework::destruction_draw::{DestructionDrawPlugin, DestructionMeshSet};
    use regia_render::CpuMaterial;

    use super::*;

    fn regia_code(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .map(str::to_string)
    }

    #[test]
    fn the_draw_method_reports_and_sets_the_options() {
        let mut app = App::new();
        let err = destruction_draw(app.world_mut(), &json!({})).expect_err("no plugin yet");
        assert_eq!(err.code, crate::protocol::NOT_FOUND);
        assert_eq!(regia_code(&err).as_deref(), Some("F0003"));
        assert!(err.message.contains("DestructionDrawSettings"), "{}", err.message);

        app.add_plugins(DestructionDrawPlugin);
        let world = app.world_mut();
        let v = destruction_draw(world, &json!({})).expect("status");
        assert_eq!(v["changed"], false);
        assert_eq!(v["destruction"], false);
        assert_eq!(v["settings"]["debris_lod"], 0);
        assert_eq!(v["settings"]["hide_intact"], true);
        assert_eq!(v["stats"]["instances_drawn"], 0);
        assert_eq!(v["stats"]["missing"], json!([]));
        assert_eq!(v["mesh_sets"], json!([]));

        let v = destruction_draw(world, &json!({ "debris_lod": 1, "hide_intact": false })).expect("set");
        assert_eq!(v["changed"], true);
        assert_eq!(v["settings"]["debris_lod"], 1);
        assert_eq!(v["settings"]["hide_intact"], false);
        assert_eq!(
            *world.resource::<DestructionDrawSettings>(),
            DestructionDrawSettings {
                debris_lod: 1,
                hide_intact: false
            }
        );

        let heat = json!({"asset": "tile", "heat_seconds": 1.0, "heat_emissive": [1.0, 0.5, 0.0]});
        let v = destruction_draw(world, &json!({"heat":heat})).expect("set heat");
        assert_eq!(v["heat"]["tile"]["heat_emissive"], heat["heat_emissive"]);
        assert_eq!(v["host"]["chunks"], 0);

        // A refused call changes nothing, whichever parameter is the bad one.
        for refused in [
            json!({ "debris_lod": 256 }),
            json!({ "debris_lod": -1 }),
            json!({ "debris_lod": 1.5 }),
            json!({ "debris_lod": "2" }),
            json!({ "hide_intact": "yes" }),
            json!({ "debris_lod": 3, "hide_intact": 1 }),
            json!({ "hide_intact": true, "debris_lod": null }),
            json!({ "hide_intact": true, "heat": {"asset":"tile","heat_emissive":[0,0,3],"heat_seconds":1} }),
            json!({ "heat": {"asset":"","heat_emissive":[1,0,0],"heat_seconds":1} }),
        ] {
            let err = destruction_draw(world, &refused).expect_err("refused");
            assert_eq!(err.code, crate::protocol::INVALID_PARAMS, "{refused}");
            let v = destruction_draw(world, &json!({})).expect("status");
            assert_eq!(v["settings"]["debris_lod"], 1, "{refused}");
            assert_eq!(v["settings"]["hide_intact"], false, "{refused}");
        }

        world.resource_mut::<DestructionMeshes>().register(
            "wall",
            DestructionMeshSet {
                chunks: Vec::new(),
                surface_material: Arc::new(CpuMaterial::default()),
                cut_material: Arc::new(CpuMaterial::default()),
            },
        );
        let v = destruction_draw(world, &json!({})).expect("status");
        assert_eq!(v["mesh_sets"], json!(["wall"]));
    }

    #[test]
    fn box_cut_stats_reports_missing_and_cached_sets() {
        let mut app = App::new();
        let err = box_cut_stats(app.world_mut(), &json!({})).expect_err("no cache");
        assert_eq!(err.code, crate::protocol::NOT_FOUND);
        assert_eq!(regia_code(&err).as_deref(), Some("F0003"));

        app.add_plugins(DestructionDrawPlugin);
        let v = box_cut_stats(app.world_mut(), &json!({})).expect("empty stats");
        assert_eq!(v["sets_cached"], 0);
        assert_eq!(v["pending"], 0);
        assert_eq!(v["triangles"], 0);
        assert!(v["last_cut_ms"].as_f64().is_some());
    }
}
