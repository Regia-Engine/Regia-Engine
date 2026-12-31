// SPDX-License-Identifier: MPL-2.0
//! `scatter.impostor_check`: CPU mesh-to-impostor handoff score (ADR-16493).
//!
//! The card test on a GPU is a separate proof. This call bakes the stand-in on the CPU, draws
//! the mesh and the impostor from the same rays, and returns the LDR-FLIP mean. It does not
//! change [`regia_terrain::scatter::impostor::ImpostorSettings::default`]. With `plant` it scores an
//! exported plant file against the captures that file carries.

use regia_app::prelude::World;
use regia_terrain::scatter::impostor::ImpostorSettings;
use regia_terrain::scatter::impostor_check::{
    BOUNDS_MEASURED, BakedTree, CROSSFADE_COVERAGE_STEP_BOUND, CROSSFADE_STEPS, CheckRequest, FadeBlend,
    HERO_GRID, HERO_RULE, IMAGE_SIDE, PROPOSED_DEFAULT_GRID, SWITCH_FLIP_MEAN_BOUND, SampleTree, bake_plant,
    bake_sample, check_baked, crossfade_baked, crossfade_luma_step_bound, imported_plant,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/impostor-switch-check.md";

fn coded(reason: &str, param: &str, message: impl Into<String>) -> RpcError {
    let mut err = RpcError::new(protocol::INVALID_PARAMS, reason, message, HINT);
    if let Some(map) = err.data.as_mut().and_then(|d| d.as_object_mut()) {
        map.insert("param".into(), Value::String(param.into()));
    }
    err
}

/// A finite whole JSON number, including `8.0`.
fn whole(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return Some(n);
    }
    if let Some(n) = value.as_u64() {
        return i64::try_from(n).ok();
    }
    let f = value.as_f64()?;
    if !f.is_finite() || f.fract() != 0.0 {
        return None;
    }
    if f < i64::MIN as f64 || f > i64::MAX as f64 {
        return None;
    }
    Some(f as i64)
}

fn optional_whole(
    params: &Value,
    key: &str,
    code: &str,
    default: u32,
    min: u32,
    max: u32,
) -> Result<u32, RpcError> {
    let Some(value) = params.get(key) else {
        return Ok(default);
    };
    let Some(n) = whole(value) else {
        return Err(coded(
            code,
            key,
            format!("`{key}` must be a whole number in {min}..={max}"),
        ));
    };
    if n < i64::from(min) || n > i64::from(max) {
        return Err(coded(
            code,
            key,
            format!("`{key}` must be a whole number in {min}..={max}"),
        ));
    }
    Ok(n as u32)
}

fn cell_size(params: &Value, default: u32) -> Result<u32, RpcError> {
    let Some(value) = params.get("cell") else {
        return Ok(default);
    };
    let Some(n) = whole(value) else {
        return Err(coded(
            "impostor_cell",
            "cell",
            "`cell` must be a power of two in 8..=128",
        ));
    };
    let Ok(n) = u32::try_from(n) else {
        return Err(coded(
            "impostor_cell",
            "cell",
            "`cell` must be a power of two in 8..=128",
        ));
    };
    if !(8..=128).contains(&n) || !n.is_power_of_two() {
        return Err(coded(
            "impostor_cell",
            "cell",
            "`cell` must be a power of two in 8..=128",
        ));
    }
    Ok(n)
}

fn trees_of(params: &Value) -> Result<Vec<SampleTree>, RpcError> {
    let Some(value) = params.get("tree") else {
        return Ok(SampleTree::all().to_vec());
    };
    let Some(name) = value.as_str() else {
        return Err(coded(
            "impostor_tree",
            "tree",
            "`tree` must be \"broadleaf\", \"conifer\", \"shrub\", or \"all\"",
        ));
    };
    if name == "all" {
        return Ok(SampleTree::all().to_vec());
    }
    SampleTree::parse(name).map(|tree| vec![tree]).ok_or_else(|| {
        coded(
            "impostor_tree",
            "tree",
            "`tree` must be \"broadleaf\", \"conifer\", \"shrub\", or \"all\"",
        )
    })
}

fn gated(grid: u32, cell: u32, image: u32) -> bool {
    let settings = ImpostorSettings {
        grid,
        cell,
        ..ImpostorSettings::default()
    }
    .sanitized();
    settings.grid == ImpostorSettings::default().grid
        && settings.cell == ImpostorSettings::default().cell
        && image == IMAGE_SIDE
}

/// Loads the plant file `plant` and picks its captures: the file's own atlas, or a fresh bake when
/// the call names a `grid` or a `cell`.
fn plant_of(world: &World, params: &Value, plant: &Value) -> Result<BakedTree, RpcError> {
    if params.get("tree").is_some() {
        return Err(coded(
            "impostor_plant",
            "plant",
            "pass `tree` or `plant`, not both",
        ));
    }
    let Some(rel) = plant.as_str() else {
        return Err(coded(
            "impostor_plant",
            "plant",
            "`plant` must be the project-relative path of an exported .glb",
        ));
    };
    let Some(hook) = world.get_resource::<crate::PlantExportHook>().copied() else {
        return Err(coded(
            "procgen_plant_host_required",
            "plant",
            "this host cannot read plant files: use the editor",
        ));
    };
    let path = crate::req_path::project_file(world, "plant", rel)?;
    let (slots, atlas) = (hook.load_plant)(&path).map_err(|e| {
        // The loader names the file by its path on this machine; the answer names the parameter.
        let shown = path.display().to_string();
        let mut err = coded(
            if e.field.is_some() {
                e.code
            } else {
                "impostor_plant"
            },
            "plant",
            e.message.replace(&shown, rel),
        );
        if let (Some(field), Some(data)) = (e.field, err.data.as_mut().and_then(Value::as_object_mut)) {
            data.insert("field".into(), json!(field));
        }
        err
    })?;
    let Some(atlas) = atlas else {
        return Err(coded(
            "impostor_plant",
            "plant",
            format!("`{rel}` carries no impostor: export it with `billboard: true`"),
        ));
    };
    let own = atlas.extras;
    let fade = own.fade_band_m();
    if params.get("grid").is_none() && params.get("cell").is_none() {
        return Ok(imported_plant(&slots, &atlas, fade));
    }
    let grid = optional_whole(params, "grid", "impostor_grid", own.grid, 2, 16)?;
    let cell = cell_size(params, own.cell)?;
    bake_plant(&slots, grid, cell, fade)
        .ok_or_else(|| coded("impostor_plant", "plant", format!("`{rel}` has no finite vertex")))
}

/// One row of `trees`, and whether it stays inside the bounds.
fn row(name: &str, baked: &BakedTree, request: &CheckRequest) -> (Value, bool) {
    let score = check_baked(baked, request);
    let fade = crossfade_baked(baked, request, FadeBlend::Linear, CROSSFADE_STEPS);
    // The cross-fade caps were measured per stand-in; a plant file is held to the FLIP bound alone.
    let steps_ok = baked.tree.is_none_or(|tree| {
        fade.max_luminance_step <= crossfade_luma_step_bound(tree)
            && fade.max_coverage_step <= CROSSFADE_COVERAGE_STEP_BOUND
    });
    let value = json!({
        "tree": name,
        "grid": baked.grid,
        "cell": baked.cell,
        "switch_distance_m": baked.fade_end_m,
        "flip_fade_start": score.at_fade_start.iter().map(|v| v.flip_mean).fold(0.0f32, f32::max),
        "flip_fade_end": score.worst_switch_flip(),
        "atlas_bytes": score.atlas_bytes,
        "bake_secs": score.bake_secs,
        "crossfade_luma_step": fade.max_luminance_step,
        "crossfade_coverage_step": fade.max_coverage_step,
    });
    (value, score.worst_flip() <= SWITCH_FLIP_MEAN_BOUND && steps_ok)
}

/// `scatter.impostor_check`.
pub fn impostor_check(world: &World, params: &Value) -> Result<Value, RpcError> {
    if !params.is_null() && !params.is_object() {
        return Err(coded("impostor_tree", "tree", "`params` must be an object"));
    }
    let params = if params.is_null() { &Value::Null } else { params };
    let engine = ImpostorSettings::default();
    let image = optional_whole(params, "image", "impostor_image", IMAGE_SIDE, 8, 64)?;
    let mut request = CheckRequest {
        image_side: image,
        ..CheckRequest::default()
    };
    let mut rows = Vec::new();
    let mut within = true;
    let is_gated = if let Some(plant) = params.get("plant") {
        let baked = plant_of(world, params, plant)?;
        (request.grid, request.cell) = (baked.grid, baked.cell);
        let (value, ok) = row(plant.as_str().unwrap_or_default(), &baked, &request);
        rows.push(value);
        within &= ok;
        image == IMAGE_SIDE && params.get("grid").is_none() && params.get("cell").is_none()
    } else {
        let trees = trees_of(params)?;
        let grid = optional_whole(params, "grid", "impostor_grid", engine.grid, 2, 16)?;
        let cell = cell_size(params, engine.cell)?;
        (request.grid, request.cell) = (grid, cell);
        for tree in trees {
            let (value, ok) = row(tree.name(), &bake_sample(tree, grid, cell), &request);
            rows.push(value);
            within &= ok;
        }
        gated(grid, cell, image)
    };
    Ok(json!({
        "metric": "flip",
        "bound": SWITCH_FLIP_MEAN_BOUND,
        "within_bound": is_gated && within,
        "gated": is_gated,
        "measured": BOUNDS_MEASURED,
        "trees": rows,
        "recommendation": {
            "default_grid": PROPOSED_DEFAULT_GRID,
            "engine_default_grid": ImpostorSettings::default().grid,
            "hero_grid": HERO_GRID,
            "rule": HERO_RULE,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_small_shrub_answers_and_stays_off_the_gate() {
        let value = impostor_check(
            &World::new(),
            &json!({"tree": "shrub", "grid": 4.0, "cell": 8, "image": 16}),
        )
        .expect("small shrub");
        assert_eq!(value["metric"], "flip");
        assert_eq!(value["gated"], false);
        assert_eq!(value["within_bound"], false);
        assert_eq!(value["recommendation"]["default_grid"], 8);
        assert_eq!(value["recommendation"]["engine_default_grid"], 8);
        assert!(
            value["recommendation"]["hero_grid"].is_null()
                || value["recommendation"]["hero_grid"].is_number()
        );
        assert_eq!(value["trees"][0]["tree"], "shrub");
        crate::contract::assert_result_named("scatter.impostor_check", &value);
    }

    #[test]
    fn bad_params_use_the_documented_codes() {
        let cases = [
            (json!({"tree": "oak"}), "impostor_tree"),
            (json!({"tree": 1}), "impostor_tree"),
            (json!({"grid": 1}), "impostor_grid"),
            (json!({"grid": 8.5}), "impostor_grid"),
            (json!({"grid": "8"}), "impostor_grid"),
            (json!({"cell": 12}), "impostor_cell"),
            (json!({"cell": "32"}), "impostor_cell"),
            (json!({"image": 7}), "impostor_image"),
            (json!({"image": null}), "impostor_image"),
            (json!({"plant": 3}), "impostor_plant"),
            (json!({"plant": "a.glb", "tree": "shrub"}), "impostor_plant"),
            (json!({"plant": "a.glb"}), "procgen_plant_host_required"),
        ];
        for (params, code) in cases {
            let err = impostor_check(&World::new(), &params).expect_err(code);
            let data = err.data.expect("data");
            assert_eq!(data["code"], code, "{params}");
            assert!(data["param"].as_str().is_some(), "{params}");
            crate::contract::assert_listed("scatter.impostor_check", code);
        }
    }
}
