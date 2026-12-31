// SPDX-License-Identifier: MPL-2.0
//! Per-frame forward variants on the agent protocol (`book/agents/forward-variants.md`,
//! ADR-10767): `render.forward_variants` reads the runtime renderer's mode, the per-frame blocks
//! the last frame used and composed, and the forward pipelines built per block set;
//! `render.set_forward_variants` sets the mode (`per_frame`, `full`, or `process` to follow the
//! process: per frame on Adreno).

use regia_app::prelude::*;
use regia_render::{
    FORWARD_EXTRA_BLOCKS, ForwardExtras, ForwardVariantMode, ForwardVariantsReport, RuntimeRenderer,
};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn no_renderer() -> RpcError {
    RpcError::not_found(
        "no RuntimeRenderer resource in this app",
        "add regia_render::RenderPlugin (a host driving FrameRenderer itself calls \
         FrameRenderer::forward_variants_report and set_forward_variant_mode)",
    )
}

fn by_extras(counts: &[(ForwardExtras, usize)]) -> Value {
    Value::Array(
        counts
            .iter()
            .map(|(extras, count)| json!({ "blocks": extras.names(), "count": count }))
            .collect(),
    )
}

fn state(report: &ForwardVariantsReport) -> Value {
    json!({
        "mode": report.mode.name(),
        "blocks": FORWARD_EXTRA_BLOCKS.iter().map(|block| block.name).collect::<Vec<_>>(),
        "used": report.used.names(),
        "composed": report.composed.names(),
        "dropped": report.dropped.names(),
        "transmit_dropped": report.transmit_dropped.names(),
        "pipelines": {
            "sets": by_extras(&report.sets_by_extras),
            "gpu_color": by_extras(&report.gpu_color_by_extras),
        },
        // ADR-10861: what each forward family composes in a frame like the last one.
        "families": Value::Array(
            report
                .families
                .iter()
                .map(|(family, composed, dropped)| {
                    json!({ "family": family.name(), "composed": composed.names(), "dropped": dropped.names() })
                })
                .collect(),
        ),
        "trimmed_modules": report.trimmed_modules,
    })
}

/// `render.forward_variants`: `{ mode, blocks, used, composed, dropped,
/// transmit_dropped, pipelines: { sets: [{ blocks,
/// count }], gpu_color: [{ blocks, count }] }, families: [{ family, composed, dropped }],
/// trimmed_modules }`.
#[doc(hidden)]
pub fn get(world: &mut World) -> Result<Value, RpcError> {
    let renderer = world.get_resource::<RuntimeRenderer>().ok_or_else(no_renderer)?;
    Ok(state(&renderer.0.forward_variants_report()))
}

/// `render.set_forward_variants { mode }`: sets the mode and answers the new state.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = crate::params::opt_str(params, "mode")?.unwrap_or_default();
    let mode = match name {
        "per_frame" => Some(ForwardVariantMode::PerFrame),
        "full" => Some(ForwardVariantMode::Full),
        "process" => None,
        _ => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "forward_variants_bad_mode",
                format!("unknown forward variants mode `{name}`"),
                "use \"per_frame\" (each frame composes the blocks it uses), \"full\" (every block, \
                 every frame) or \"process\" (the process default: per frame on Adreno)",
            ));
        }
    };
    let mut renderer = world
        .get_resource_mut::<RuntimeRenderer>()
        .ok_or_else(no_renderer)?;
    renderer.0.set_forward_variant_mode(mode);
    Ok(state(&renderer.0.forward_variants_report()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::FrameRenderer;

    fn world() -> World {
        let mut world = World::new();
        world.insert_resource(RuntimeRenderer(FrameRenderer::new()));
        world
    }

    fn code(err: &RpcError) -> Option<&str> {
        err.data.as_ref()?.get("code")?.as_str()
    }

    #[test]
    fn reads_the_variants_and_sets_the_mode() {
        let mut world = world();
        let got = get(&mut world).expect("read");
        assert_eq!(
            got["blocks"],
            json!([
                "debug_views",
                "extra_lights",
                "ambient_volumes",
                "far_band",
                "interior_bake",
                "mesh_occluders",
                "pane_trace",
                "card_maps"
            ])
        );
        assert_eq!(got["used"], json!([]), "no frame drawn yet");
        let families = got["families"].as_array().expect("families");
        assert_eq!(families.len(), regia_render::ForwardFamily::EVERY.len());
        assert_eq!(families[0]["family"], "glass");
        assert_eq!(families[0]["dropped"], json!([]), "{got}");
        assert_eq!(got["trimmed_modules"], 0, "{got}");
        assert_eq!(got["pipelines"]["sets"], json!([]));
        let got = set(&mut world, &json!({ "mode": "per_frame" })).expect("per frame");
        assert_eq!(got["mode"], "per_frame");
        let got = set(&mut world, &json!({ "mode": "full" })).expect("full");
        assert_eq!(got["mode"], "full");
        let got = set(&mut world, &json!({ "mode": "process" })).expect("process");
        assert!(got["mode"] == "full" || got["mode"] == "per_frame", "{got}");
    }

    #[test]
    fn a_bad_mode_and_a_missing_renderer_are_refused() {
        let mut world = world();
        let err = set(&mut world, &json!({ "mode": "sometimes" })).expect_err("bad mode");
        assert_eq!(code(&err), Some("forward_variants_bad_mode"));
        let err = set(&mut world, &json!({})).expect_err("no mode");
        assert_eq!(code(&err), Some("forward_variants_bad_mode"));
        let mut empty = World::new();
        assert!(get(&mut empty).is_err());
    }
}
