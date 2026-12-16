// SPDX-License-Identifier: MPL-2.0
//! Planar reflection views on the agent protocol (`book/agents/planar-reflections.md`,
//! ADR-14607): `render.planar_reflections` reads what the newest `Render` schedule did with the
//! frame's [`regia_render::PlanarReflector`]s ([`regia_render::planar_reflection_stats`]): the
//! budget and where it came from, and per reflector whether it drew a view or why it fell back to
//! screen-space reflections.

use regia_app::prelude::*;
use regia_render::{PlanarReflectionRow, PlanarReflectionStats};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn row_json(row: &PlanarReflectionRow) -> Value {
    json!({
        "entity": row.entity,
        "drawn": row.skip.is_none() && row.error.is_none(),
        "skip": row.skip.map(regia_render::PlanarReflectionSkip::as_str),
        "distance": row.distance,
        "size": row.size,
        // View ids sit high in the u64 range; a hex string keeps every bit in JSON clients.
        "view_id": row.view_id.map(|id| format!("{id:#018x}")),
        "clip_from_world": row.clip_from_world.map(|m| m.to_cols_array()),
        "cpu_ms": row.cpu_ms,
        "gpu_ms": row.gpu_ms,
        "error": row.error,
    })
}

fn stats_json(stats: &PlanarReflectionStats) -> Value {
    json!({
        "budget": {
            "max_views": stats.budget.max_views,
            "max_texels": stats.budget.max_texels,
            "source": stats.budget_source.as_str(),
        },
        "reflectors": stats.reflectors,
        "screen_space": stats.screen_space,
        "drawn": stats.drawn,
        "texels": stats.texels,
        "cpu_ms": stats.cpu_ms,
        "gpu_ms": stats.gpu_ms,
        "seq": stats.seq,
        "rows": stats.rows.iter().map(row_json).collect::<Vec<_>>(),
    })
}

/// `render.planar_reflections {}`: `{ budget: { max_views, max_texels, source }, reflectors,
/// screen_space, drawn, texels, cpu_ms, gpu_ms, seq, rows: [{ entity, drawn, skip, distance,
/// size, view_id, clip_from_world, cpu_ms, gpu_ms, error }] }`. `seq` 0: no `Render` schedule has
/// planned reflections yet (no `RenderPlugin`, or no frame drawn).
pub(crate) fn get(_world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    Ok(stats_json(&regia_render::planar_reflection_stats()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{PlanarBudgetSource, PlanarReflectionBudget, PlanarReflectionSkip};

    #[test]
    fn before_any_frame_the_report_is_empty() {
        let mut world = World::new();
        let got = get(&mut world, &json!({})).expect("always answers");
        assert!(got["rows"].is_array(), "{got}");
        assert!(got["budget"]["source"].is_string(), "{got}");
    }

    #[test]
    fn rows_name_the_skip_reason_and_the_view() {
        let stats = PlanarReflectionStats {
            budget: PlanarReflectionBudget {
                max_views: 2,
                max_texels: 100,
            },
            budget_source: PlanarBudgetSource::Resource,
            reflectors: 2,
            drawn: 1,
            texels: 96 * 64,
            rows: vec![
                PlanarReflectionRow {
                    entity: 5,
                    distance: 4.0,
                    size: [96, 64],
                    skip: None,
                    view_id: Some(regia_render::planar_reflection_view_id(0)),
                    clip_from_world: Some(regia_core::glam::Mat4::IDENTITY),
                    cpu_ms: 0.5,
                    gpu_ms: 0.25,
                    error: None,
                },
                PlanarReflectionRow {
                    entity: 6,
                    distance: 300.0,
                    size: [96, 64],
                    skip: Some(PlanarReflectionSkip::TooFar),
                    view_id: None,
                    clip_from_world: None,
                    cpu_ms: 0.0,
                    gpu_ms: 0.0,
                    error: None,
                },
            ],
            ..PlanarReflectionStats::default()
        };
        let got = stats_json(&stats);
        assert_eq!(got["budget"]["source"], "resource");
        assert_eq!(got["drawn"], 1);
        assert_eq!(got["rows"][0]["drawn"], true);
        assert_eq!(got["rows"][0]["view_id"], "0xfd01000000000000");
        assert_eq!(got["rows"][0]["clip_from_world"][0], 1.0);
        assert_eq!(got["rows"][1]["drawn"], false);
        assert_eq!(got["rows"][1]["skip"], "too_far");
        assert!(got["rows"][1]["view_id"].is_null());
    }
}
